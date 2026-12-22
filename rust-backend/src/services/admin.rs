use crate::{
    app_state::AppState,
    error::AppError,
    models::{
        admin::*,
        membership::{Membership, MembershipPlan},
        user::User,
    },
    services::{ids, notification, notification_log::{self as nlog, LogMeta}, reminder_jobs, settings, upi_pay},
};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::sync::Arc;
use uuid::Uuid;

// ── Dashboard ─────────────────────────────────────────────────────────────────

pub async fn get_dashboard(state: &Arc<AppState>) -> crate::error::Result<DashboardStats> {
    let total_students: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE role = 'STUDENT'")
            .fetch_one(&state.db)
            .await?;

    let active_students: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE role = 'STUDENT' AND is_active = true")
            .fetch_one(&state.db)
            .await?;

    let active_memberships: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM memberships WHERE status = 'ACTIVE'")
            .fetch_one(&state.db)
            .await?;

    let expiring_this_week: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM memberships WHERE status = 'ACTIVE'
         AND end_date BETWEEN CURRENT_DATE AND CURRENT_DATE + INTERVAL '7 days'",
    )
    .fetch_one(&state.db)
    .await?;

    let total_seats: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM seats WHERE is_active = true")
            .fetch_one(&state.db)
            .await?;

    // Matches Java's `occupiedSeats = activeMem` exactly — the dashboard counts
    // occupancy by membership, not by actual seat_bookings rows, which is
    // exactly why `orphaned_seat_memberships` (an ACTIVE membership with no
    // matching seat_bookings row — see `get_orphaned_seats`) is tracked as
    // its own separate metric rather than folded into this count.
    let occupied_seats = active_memberships;

    let orphaned_seat_memberships: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM memberships m
         WHERE m.status = 'ACTIVE'
           AND NOT EXISTS (
               SELECT 1 FROM seat_bookings sb
               WHERE sb.membership_id = m.id AND sb.status = 'ACTIVE'
           )",
    )
    .fetch_one(&state.db)
    .await?;

    let revenue_today: Option<Decimal> = sqlx::query_scalar(
        "SELECT SUM(amount) FROM payments WHERE status = 'SUCCESS' AND DATE(created_at) = CURRENT_DATE",
    )
    .fetch_one(&state.db)
    .await?;

    let revenue_this_month: Option<Decimal> = sqlx::query_scalar(
        "SELECT SUM(amount) FROM payments WHERE status = 'SUCCESS'
         AND DATE_TRUNC('month', created_at) = DATE_TRUNC('month', NOW())",
    )
    .fetch_one(&state.db)
    .await?;

    let payments_this_month: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM payments WHERE status = 'SUCCESS' AND payment_gateway IS DISTINCT FROM 'ADJUSTMENT'
         AND DATE_TRUNC('month', created_at) = DATE_TRUNC('month', NOW())",
    )
    .fetch_one(&state.db)
    .await?;

    let total_visitors: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM visitor_events")
            .fetch_one(&state.db)
            .await?;

    let visitors_today: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM visitor_events WHERE DATE(created_at) = CURRENT_DATE",
    )
    .fetch_one(&state.db)
    .await?;

    let expired_memberships: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM memberships WHERE status = 'EXPIRED'")
            .fetch_one(&state.db)
            .await?;

    Ok(DashboardStats {
        total_students,
        active_students,
        active_memberships,
        expired_memberships,
        expiring_this_week,
        orphaned_seat_memberships,
        total_seats,
        occupied_seats,
        available_seats: (total_seats - occupied_seats).max(0),
        revenue_today: revenue_today.unwrap_or_default(),
        revenue_this_month: revenue_this_month.unwrap_or_default(),
        payments_this_month,
        total_visitors,
        visitors_today,
    })
}

// ── Students ──────────────────────────────────────────────────────────────────

const STUDENT_SELECT: &str = "
    SELECT
        u.id, u.name, u.mobile, u.email, u.photo_url, u.aadhaar_url,
        u.is_active, u.created_at AS joined_at, u.gender, u.address, u.date_of_birth,
        m.id AS membership_id, m.plan_id AS membership_plan_id, mp.name AS plan_name,
        CASE WHEN m.status IN ('ACTIVE', 'GRACE') THEN COALESCE(m.seat_number, (
            SELECT s.seat_number FROM seat_bookings sb
            JOIN seats s ON s.id = sb.seat_id
            WHERE sb.membership_id = m.id AND sb.status = 'ACTIVE'
            LIMIT 1
        )) END AS seat_number, m.shift,
        m.start_date AS membership_start, m.end_date AS membership_end,
        (SELECT MIN(fm.start_date) FROM memberships fm
         WHERE fm.user_id = u.id AND fm.status != 'PENDING') AS first_membership_start,
        m.status AS membership_status,
        (m.end_date - CURRENT_DATE)::int AS days_remaining,
        CASE WHEN p.payment_gateway = 'CASH' THEN 'CASH'
             WHEN p.payment_gateway = 'UPI-QR' THEN 'UPI-QR'
             WHEN p.payment_gateway IS NOT NULL THEN 'ONLINE-PG'
             ELSE NULL END AS payment_mode,
        ps.pending_amount,
        m.dues_amount,
        cur.status AS current_status, cur.end_date AS current_end_date,
        le.status AS latest_ever_status
    FROM users u
    LEFT JOIN LATERAL (
        -- Never PENDING: an abandoned/never-paid-for checkout must not read as
        -- \"has a membership\" — matches Java's getAllStudents (mem is only
        -- ACTIVE/GRACE, falling back to the latest non-PENDING row otherwise).
        -- GRACE outranks ACTIVE, mirroring the `cur` lateral below.
        SELECT * FROM memberships WHERE user_id = u.id AND status != 'PENDING'
        ORDER BY
            CASE WHEN status = 'GRACE' THEN 0 WHEN status = 'ACTIVE' THEN 1 ELSE 2 END,
            CASE WHEN status IN ('ACTIVE', 'GRACE') THEN end_date END DESC,
            created_at DESC
        LIMIT 1
    ) m ON true
    LEFT JOIN membership_plans mp ON mp.id = m.plan_id
    LEFT JOIN LATERAL (
        SELECT payment_gateway FROM payments
        WHERE membership_id = m.id AND status = 'SUCCESS' AND payment_gateway IS DISTINCT FROM 'ADJUSTMENT'
        ORDER BY created_at DESC LIMIT 1
    ) p ON true
    LEFT JOIN LATERAL (
        SELECT COALESCE(SUM(pending_amount), 0)::numeric AS pending_amount
        FROM payments WHERE user_id = u.id AND status = 'SUCCESS'
    ) ps ON true
    LEFT JOIN LATERAL (
        SELECT status, end_date FROM memberships
        WHERE user_id = u.id AND status IN ('ACTIVE', 'GRACE')
        ORDER BY CASE WHEN status = 'GRACE' THEN 0 ELSE 1 END, end_date DESC
        LIMIT 1
    ) cur ON true
    LEFT JOIN LATERAL (
        SELECT status FROM memberships
        WHERE user_id = u.id AND status != 'PENDING'
        ORDER BY created_at DESC LIMIT 1
    ) le ON true";

// Also sums what the matched students owe (partial-payment pending_amount +
// grace dues_amount) so the Pending/Grace tabs can show a total for the whole
// filtered set, not just the loaded page.
const STUDENT_COUNT_FROM: &str = "
    SELECT COUNT(*), COALESCE(SUM(COALESCE(ps.pending_amount, 0) + COALESCE(m.dues_amount, 0)), 0)::numeric
    FROM users u
    LEFT JOIN LATERAL (
        -- SELECT * (not just status) so the seat-number search predicate below
        -- can read m.seat_number/m.id, matching STUDENT_SELECT's `m` lateral.
        SELECT * FROM memberships WHERE user_id = u.id AND status != 'PENDING'
        ORDER BY
            CASE WHEN status = 'GRACE' THEN 0 WHEN status = 'ACTIVE' THEN 1 ELSE 2 END,
            CASE WHEN status IN ('ACTIVE', 'GRACE') THEN end_date END DESC,
            created_at DESC
        LIMIT 1
    ) m ON true
    LEFT JOIN LATERAL (
        SELECT COALESCE(SUM(pending_amount), 0)::numeric AS pending_amount
        FROM payments WHERE user_id = u.id AND status = 'SUCCESS'
    ) ps ON true
    LEFT JOIN LATERAL (
        SELECT status, end_date FROM memberships
        WHERE user_id = u.id AND status IN ('ACTIVE', 'GRACE')
        ORDER BY CASE WHEN status = 'GRACE' THEN 0 ELSE 1 END, end_date DESC
        LIMIT 1
    ) cur ON true
    LEFT JOIN LATERAL (
        SELECT status FROM memberships
        WHERE user_id = u.id AND status != 'PENDING'
        ORDER BY created_at DESC LIMIT 1
    ) le ON true";

// Mirrors the `seat_number` projection in STUDENT_SELECT so seat-based search
// matches exactly what the admin sees in the Seat & Shift column — only a
// currently-held (ACTIVE/GRACE) seat is searchable, not a released one.
const SEAT_NUMBER_EXPR: &str = "CASE WHEN m.status IN ('ACTIVE', 'GRACE') THEN COALESCE(m.seat_number, (
        SELECT s.seat_number FROM seat_bookings sb
        JOIN seats s ON s.id = sb.seat_id
        WHERE sb.membership_id = m.id AND sb.status = 'ACTIVE'
        LIMIT 1
    )) END";

pub async fn list_students(
    state: &Arc<AppState>,
    page: i64,
    size: i64,
    search: Option<&str>,
    status: Option<&str>,
    membership_status: Option<&str>,
    sort_by: Option<&str>,
    sort_dir: Option<&str>,
) -> crate::error::Result<(Vec<StudentListItem>, i64, Decimal)> {
    let offset = page * size;
    let pattern = search.map(|s| format!("%{s}%"));

    let order_col = match sort_by.unwrap_or("createdAt") {
        "name" => "u.name",
        "mobile" => "u.mobile",
        "seatNumber" => "COALESCE(m.seat_number, '')",
        "endDate" => "COALESCE(m.end_date, '9999-12-31'::date)",
        "paymentMode" => "COALESCE(p.payment_gateway, '')",
        "pendingAmount" => "COALESCE(ps.pending_amount, 0)",
        "isActive" => "u.is_active",
        _ => "u.created_at",
    };
    let order_dir = if sort_dir == Some("asc") { "ASC" } else { "DESC" };

    let grace_days = settings::grace_days(state).await;

    let mut extra: Vec<String> = vec![];
    if let Some("ACTIVE") = status { extra.push("u.is_active = true".into()); }
    else if let Some("INACTIVE") = status { extra.push("u.is_active = false".into()); }
    // These mirror services::membership::resolve_display_status's buckets — kept in sync manually
    // since the display status itself is computed in Rust after the row comes back, not in SQL.
    match membership_status {
        Some("ACTIVE") => extra.push("m.status = 'ACTIVE'".into()),
        Some("INACTIVE") => extra.push("(m.status IS NULL OR m.status != 'ACTIVE')".into()),
        Some("NEW") => extra.push("cur.status IS NULL AND (le.status IS NULL OR le.status NOT IN ('EXPIRED', 'CANCELLED'))".into()),
        Some("RELEASED") => extra.push("cur.status IS NULL AND le.status IN ('EXPIRED', 'CANCELLED')".into()),
        Some("GRACE") => extra.push(format!("cur.status = 'GRACE' AND (CURRENT_DATE - cur.end_date) <= {grace_days}")),
        Some("GRACE_OVERDUE") => extra.push(format!("cur.status = 'GRACE' AND (CURRENT_DATE - cur.end_date) > {grace_days}")),
        Some("PENDING") => extra.push("cur.status IS NOT NULL AND cur.status != 'GRACE' AND COALESCE(ps.pending_amount, 0) > 0".into()),
        Some("PAID") => extra.push("cur.status IS NOT NULL AND cur.status != 'GRACE' AND COALESCE(ps.pending_amount, 0) <= 0".into()),
        _ => {}
    }

    let filter = if extra.is_empty() { String::new() } else { format!("AND {}", extra.join(" AND ")) };

    if let Some(ref pat) = pattern {
        // Seat search accepts "a1", "B15", "D-10", "d 10" etc — strip
        // everything but letters/digits and uppercase before matching, since
        // stored seat numbers are plain "A1".."D28" with no separators.
        let raw = search.expect("pattern is Some only when search is Some");
        let seat_cleaned: String = raw.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let seat_pat = format!("%{}%", seat_cleaned.to_uppercase());

        let sql = format!(
            "{STUDENT_SELECT} WHERE u.role = 'STUDENT' {filter}
             AND (u.name ILIKE $3 OR u.mobile ILIKE $3 OR u.email ILIKE $3
                  OR UPPER(COALESCE({SEAT_NUMBER_EXPR}, '')) LIKE $4)
             ORDER BY {order_col} {order_dir} NULLS LAST LIMIT $1 OFFSET $2"
        );
        let mut users = sqlx::query_as::<_, StudentListItem>(&sql)
            .bind(size).bind(offset).bind(pat).bind(&seat_pat)
            .fetch_all(&state.db).await?;

        let count_sql = format!(
            "{STUDENT_COUNT_FROM} WHERE u.role = 'STUDENT' {filter}
             AND (u.name ILIKE $1 OR u.mobile ILIKE $1 OR u.email ILIKE $1
                  OR UPPER(COALESCE({SEAT_NUMBER_EXPR}, '')) LIKE $2)"
        );
        let (total, pending_total): (i64, Decimal) = sqlx::query_as(&count_sql)
            .bind(pat).bind(&seat_pat).fetch_one(&state.db).await?;

        attach_display_status(state, &mut users).await;
        Ok((users, total, pending_total))
    } else {
        let sql = format!(
            "{STUDENT_SELECT} WHERE u.role = 'STUDENT' {filter}
             ORDER BY {order_col} {order_dir} NULLS LAST LIMIT $1 OFFSET $2"
        );
        let mut users = sqlx::query_as::<_, StudentListItem>(&sql)
            .bind(size).bind(offset)
            .fetch_all(&state.db).await?;

        let count_sql = format!("{STUDENT_COUNT_FROM} WHERE u.role = 'STUDENT' {filter}");
        let (total, pending_total): (i64, Decimal) = sqlx::query_as(&count_sql)
            .fetch_one(&state.db).await?;

        attach_display_status(state, &mut users).await;
        Ok((users, total, pending_total))
    }
}

async fn attach_display_status(state: &Arc<AppState>, students: &mut [StudentListItem]) {
    let grace_days = settings::grace_days(state).await;
    for s in students.iter_mut() {
        s.display_status = crate::services::membership::resolve_display_status(
            s.current_status.as_deref(),
            s.current_end_date,
            s.pending_amount,
            s.latest_ever_status.as_deref(),
            grace_days,
        )
        .to_string();
    }
}

pub async fn get_student(state: &Arc<AppState>, user_id: Uuid) -> crate::error::Result<StudentListItem> {
    let sql = format!("{STUDENT_SELECT} WHERE u.id = $1");
    let mut student = sqlx::query_as::<_, StudentListItem>(&sql)
        .bind(user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Student not found".into()))?;
    attach_display_status(state, std::slice::from_mut(&mut student)).await;
    Ok(student)
}

pub async fn update_student_status(
    state: &Arc<AppState>,
    user_id: Uuid,
    is_active: bool,
) -> crate::error::Result<()> {
    sqlx::query(
        "UPDATE users SET is_active = $2, updated_at = NOW() WHERE id = $1",
    )
    .bind(user_id)
    .bind(is_active)
    .execute(&state.db)
    .await
    .map(|_| ())
    .map_err(AppError::Database)
}

pub async fn update_student(
    state: &Arc<AppState>,
    user_id: Uuid,
    req: &AdminUpdateStudentRequest,
) -> crate::error::Result<StudentListItem> {
    // The edit form always resends the join date, so only an actual change
    // may touch membership dates.
    let old_joined: Option<NaiveDate> = sqlx::query_scalar("SELECT created_at::date FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(&state.db)
        .await?
        .flatten();

    sqlx::query(
        "UPDATE users SET
            name          = COALESCE($2, name),
            email         = COALESCE($3, email),
            address       = COALESCE($4, address),
            gender        = COALESCE($5, gender),
            date_of_birth = COALESCE($6, date_of_birth),
            mobile        = COALESCE($7, mobile),
            created_at    = COALESCE($8, created_at),
            updated_at    = NOW()
         WHERE id = $1",
    )
    .bind(user_id)
    .bind(&req.name)
    .bind(&req.email)
    .bind(&req.address)
    .bind(&req.gender)
    .bind(req.date_of_birth)
    .bind(&req.mobile)
    .bind(req.joined_at.and_then(|d| d.and_hms_opt(0, 0, 0)))
    .execute(&state.db)
    .await
    .map_err(AppError::Database)?;

    // Shifting the join date shifts an in-progress membership's dates by the
    // same number of days. Shift, never recompute from the plan length: a
    // membership renewed in place (clear dues, cash renewal) keeps its
    // original start_date, so recomputing would drop every renewed month.
    // Once a membership has been renewed (more than one successful payment),
    // its dates are backed by paid periods, so the join date is profile-only:
    // shifting would hand out or take away paid days.
    let shift_days = match (req.joined_at, old_joined) {
        (Some(new), Some(old)) if new != old => (new - old).num_days() as i32,
        _ => 0,
    };
    if shift_days != 0 {
        if let Some((mem_id, shift, old_start, old_end)) = sqlx::query_as::<_, (Uuid, Option<String>, NaiveDate, NaiveDate)>(
            "SELECT id, shift, start_date, end_date FROM memberships
             WHERE user_id = $1 AND status = 'ACTIVE' AND end_date >= CURRENT_DATE
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(user_id)
        .fetch_optional(&state.db)
        .await?
        {
            let paid_terms: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM payments WHERE membership_id = $1 AND status = 'SUCCESS'",
            )
            .bind(mem_id)
            .fetch_one(&state.db)
            .await?;
            if paid_terms > 1 {
                return get_student(state, user_id).await;
            }

            let mut tx = state.db.begin().await?;
            sqlx::query("UPDATE memberships SET start_date = start_date + $2, end_date = end_date + $2 WHERE id = $1")
                .bind(mem_id)
                .bind(shift_days)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE seat_bookings SET booking_date = booking_date + $2, end_date = end_date + $2 WHERE membership_id = $1 AND status = 'ACTIVE'")
                .bind(mem_id)
                .bind(shift_days)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;

            // ACTIVE, so the end is a real date, never the GRACE sentinel.
            if let Some(shift) = shift.as_deref() {
                let d = chrono::Duration::days(shift_days as i64);
                let from = old_start.min(old_start + d);
                let to = old_end.max(old_end + d);
                crate::services::seat::invalidate_seat_cache(state, shift, from, to).await;
            }
        }
    }

    get_student(state, user_id).await
}

pub async fn delete_student(state: &Arc<AppState>, user_id: Uuid) -> crate::error::Result<()> {
    let mut tx = state.db.begin().await.map_err(AppError::Database)?;

    sqlx::query("DELETE FROM seat_bookings WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(AppError::Database)?;

    sqlx::query("DELETE FROM payments WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(AppError::Database)?;

    sqlx::query("DELETE FROM memberships WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(AppError::Database)?;

    sqlx::query("DELETE FROM feedbacks WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(AppError::Database)?;

    sqlx::query("DELETE FROM users WHERE id = $1 AND role = 'STUDENT'")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(AppError::Database)?;

    tx.commit().await.map_err(AppError::Database)?;
    Ok(())
}

pub async fn get_student_payments(
    state: &Arc<AppState>,
    user_id: Uuid,
) -> crate::error::Result<Vec<StudentPaymentItem>> {
    sqlx::query_as::<_, StudentPaymentItem>(
        r#"SELECT p.id, p.membership_id, p.amount, p.pending_amount, p.payment_gateway,
                  p.gateway_order_id, p.gateway_payment_id, p.invoice_id, p.status,
                  p.coupon_code, p.discount_amount,
                  p.created_at AS paid_at,
                  mp.name AS plan_name, m.shift, m.seat_number,
                  -- the term this payment bought, not the membership's whole span
                  p.period_start AS start_date, p.period_end AS end_date
           FROM payments p
           LEFT JOIN memberships m       ON m.id = p.membership_id
           LEFT JOIN membership_plans mp ON mp.id = m.plan_id
           WHERE p.user_id = $1
           ORDER BY p.created_at DESC"#,
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await
    .map_err(AppError::Database)
}

pub async fn get_pending_fees(
    state: &Arc<AppState>,
) -> crate::error::Result<Vec<PendingFeeItem>> {
    sqlx::query_as::<_, PendingFeeItem>(
        r#"SELECT u.id, u.name, u.mobile, u.email,
                  COALESCE(m.seat_number, (
                      SELECT s.seat_number FROM seat_bookings sb
                      JOIN seats s ON s.id = sb.seat_id
                      WHERE sb.membership_id = m.membership_id AND sb.status = 'ACTIVE'
                      LIMIT 1
                  )) AS seat_number,
                  m.end_date AS membership_end,
                  SUM(p.pending_amount) AS pending_amount
           FROM users u
           JOIN payments p ON p.user_id = u.id
           LEFT JOIN LATERAL (
               SELECT id AS membership_id, seat_number, end_date, status FROM memberships
               WHERE user_id = u.id AND status != 'PENDING'
               ORDER BY
                   CASE WHEN status = 'GRACE' THEN 0 WHEN status = 'ACTIVE' THEN 1 ELSE 2 END,
                   CASE WHEN status IN ('ACTIVE', 'GRACE') THEN end_date END DESC,
                   created_at DESC
               LIMIT 1
           ) m ON true
           WHERE p.pending_amount > 0 AND p.status = 'SUCCESS'
             -- Excludes released students: when a student has no ACTIVE/GRACE
             -- membership, the lateral join above falls back to their most
             -- recent row regardless of status, which is 'EXPIRED' exactly
             -- when resolve_display_status would compute them as RELEASED.
             AND (m.status IS NULL OR m.status != 'EXPIRED')
           GROUP BY u.id, u.name, u.mobile, u.email, m.seat_number, m.membership_id, m.end_date
           ORDER BY SUM(p.pending_amount) DESC"#,
    )
    .fetch_all(&state.db)
    .await
    .map_err(AppError::Database)
}

pub async fn clear_pending_fees(
    state: &Arc<AppState>,
    user_id: Uuid,
    amount_cleared: Decimal,
    payment_mode: Option<&str>,
) -> crate::error::Result<()> {
    if amount_cleared <= Decimal::ZERO {
        return Err(AppError::BadRequest("Amount to clear must be positive".into()));
    }

    let (mode_db, mode_label) = resolve_admin_payment_mode(payment_mode)?;

    let rows = sqlx::query_as::<_, (Uuid, Uuid, Decimal)>(
        "SELECT id, membership_id, pending_amount FROM payments
         WHERE user_id = $1 AND status = 'SUCCESS' AND pending_amount > 0
         ORDER BY created_at ASC",
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await?;

    let total_pending: Decimal = rows.iter().map(|(_, _, p)| *p).sum();
    if amount_cleared > total_pending {
        return Err(AppError::BadRequest(
            "Amount to clear exceeds the outstanding pending balance".into(),
        ));
    }
    let remainder = total_pending - amount_cleared;

    // Zero out every existing pending row, then record this clearance as its own
    // cash payment (with the leftover as its pending_amount) — same mechanism as
    // clear_dues, giving this transaction a real invoice_id for the receipt below.
    let membership_id = rows.first().map(|(_, m, _)| *m).ok_or_else(|| {
        AppError::BadRequest("No outstanding pending balance for this student".into())
    })?;
    for (payment_id, _, _) in &rows {
        sqlx::query("UPDATE payments SET pending_amount = 0, updated_at = NOW() WHERE id = $1")
            .bind(payment_id)
            .execute(&state.db)
            .await?;
    }

    let invoice_id = ids::generate_invoice_id();
    sqlx::query(
        "INSERT INTO payments (membership_id, user_id, amount, pending_amount, payment_gateway, invoice_id, status)
         VALUES ($1, $2, $3, $4, $5, $6, 'SUCCESS')",
    )
    .bind(membership_id)
    .bind(user_id)
    .bind(amount_cleared)
    .bind(remainder)
    .bind(mode_db)
    .bind(&invoice_id)
    .execute(&state.db)
    .await?;

    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(&state.db)
        .await?;
    let membership = crate::services::membership::get_active_membership(state, user_id).await?;

    let pf_setting = settings::setting_for(state, "PENDING_FEE_CLEARED").await;
    if pf_setting.send_to_student {
        let msg = settings::apply_hindi(
            &format!("Your pending library fee of Rs.{amount_cleared:.0} has been cleared. Thank you! - Target Zone Library Team"),
            &pf_setting, true,
        );
        notification::send_direct_message(
            state, &LogMeta::auto(user_id, nlog::PENDING_FEE_CLEARED),
            user.mobile.as_deref(), user.email.as_deref(), &msg,
        ).await;
    }
    if pf_setting.send_to_admin {
        let seat = membership.as_ref().and_then(|m| m.seat_number.as_deref()).unwrap_or("\u{2014}");
        let admin_msg = format!(
            "Pending Fee Cleared\nStudent: {}\nSeat: {seat}\nAmount: Rs.{amount_cleared:.0}", user.name
        );
        if !state.config.admin_whatsapp.is_empty() {
            notification::send_whatsapp_to(state, &state.config.admin_whatsapp.clone(), &admin_msg).await;
        }
        notification::send_email_to(state, &state.config.admin_email.clone(), "Message from Target Zone", &admin_msg).await;
    }

    let s = state.clone();
    let receipt_event = notification::PaymentReceiptInfo {
        user_id,
        user_name: user.name.clone(),
        user_mobile: user.mobile.clone(),
        user_email: user.email.clone(),
        invoice_id,
        amount_paid: amount_cleared,
        amount_pending: remainder,
        plan_name: membership.as_ref().map(|m| m.plan_name.clone()).unwrap_or_default(),
        seat_number: membership.as_ref().and_then(|m| m.seat_number.clone()),
        valid_upto: membership.as_ref().map(|m| m.end_date),
        payment_method: mode_label.into(),
    };
    tokio::spawn(async move {
        notification::send_payment_receipt_typed(&s, &receipt_event, "DUES_CLEARED", None).await
    });

    Ok(())
}

/// Find-or-create by mobile — mirrors Java's `ImportService.findOrCreateUser`.
/// Calling this twice with the same phone must not throw a conflict: the
/// second call is a no-op that just returns the already-imported student.
pub async fn import_student(
    state: &Arc<AppState>,
    req: &ImportStudentRequest,
) -> crate::error::Result<User> {
    let phone: String = req
        .mobile
        .as_deref()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect();
    if phone.is_empty() {
        return Err(AppError::BadRequest("Phone number is invalid".into()));
    }

    if let Some(existing) = sqlx::query_as::<_, User>("SELECT * FROM users WHERE mobile = $1")
        .bind(&phone)
        .fetch_optional(&state.db)
        .await?
    {
        return Ok(existing);
    }

    // A blank email cell from a CSV import (or a blank admin form field)
    // arrives as Some("") — normalize to None the same way auth::register
    // does, or a second blank-email import collides on users.email's UNIQUE
    // constraint against the first one.
    let email = req
        .email
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(|e| e.to_lowercase());

    sqlx::query_as::<_, User>(
        "INSERT INTO users (name, mobile, email, address, gender, date_of_birth, role, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, 'STUDENT', NOW()) RETURNING *",
    )
    .bind(req.name.trim())
    .bind(&phone)
    .bind(&email)
    .bind(&req.address)
    .bind(&req.gender)
    .bind(req.date_of_birth)
    .fetch_one(&state.db)
    .await
    .map_err(|e| {
        if e.to_string().contains("unique") {
            AppError::Conflict("User already exists".into())
        } else {
            AppError::Database(e)
        }
    })
}

/// Separate from `import_student` above (matching Java's separate
/// `importSingleStudentWithPhoto`) so the existing JSON contract used by the
/// web frontend and Android app is untouched — this one is multipart with an
/// optional photo attached to the same find-or-create-by-mobile student.
pub async fn import_student_with_photo(
    state: &Arc<AppState>,
    name: &str,
    phone: &str,
    photo: Option<(Option<String>, Vec<u8>)>,
) -> crate::error::Result<crate::models::admin::ImportWithPhotoResponse> {
    let clean_phone: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
    if clean_phone.is_empty() {
        return Err(AppError::BadRequest("Phone number is invalid".into()));
    }

    let user = if let Some(existing) = sqlx::query_as::<_, User>("SELECT * FROM users WHERE mobile = $1")
        .bind(&clean_phone)
        .fetch_optional(&state.db)
        .await?
    {
        existing
    } else {
        sqlx::query_as::<_, User>(
            "INSERT INTO users (name, mobile, role, created_at) VALUES ($1, $2, 'STUDENT', NOW()) RETURNING *",
        )
        .bind(name.trim())
        .bind(&clean_phone)
        .fetch_one(&state.db)
        .await?
    };

    let mut photo_url = None;
    if let Some((content_type, data)) = photo {
        if !data.is_empty() {
            crate::services::user::validate_upload(
                content_type.as_deref(),
                &data,
                crate::services::user::IMAGE_CONTENT_TYPES,
                "Invalid file type. Only JPEG, PNG, WebP allowed.",
            )?;
            let url = crate::services::user::save_file(
                &state.config.upload_dir,
                user.id,
                "photo",
                "photo.jpg",
                &data,
            )
            .await?;
            sqlx::query("UPDATE users SET photo_url = $2 WHERE id = $1")
                .bind(user.id)
                .bind(&url)
                .execute(&state.db)
                .await?;
            photo_url = Some(url);
        }
    }

    Ok(crate::models::admin::ImportWithPhotoResponse {
        message: "Student added successfully".to_string(),
        photo_url,
    })
}

// Bulk import is a cash-enrollment pipeline, not a contact-list import: each
// row produces a real User + Membership + Payment + seat booking, matching
// Java's ImportService.processRow. Column layout is fixed-position (matching
// the Java-generated template), not header-name-based:
//   [1]=name [2]=phone [3]=fees [4]=join date [5]=seat number
const IMPORT_DATE_FORMATS: &[&str] = &[
    "%m-%d-%Y",
    "%d-%m-%Y",
    "%d/%m/%Y",
    "%Y-%m-%d",
    "%m/%d/%Y",
    "%d/%m/%y",
    "%m/%d/%y",
];

pub async fn bulk_import_students(
    state: &Arc<AppState>,
    data: &[u8],
    filename: &str,
) -> crate::error::Result<ImportResult> {
    let lower = filename.to_lowercase();
    let rows: Vec<Vec<String>> = if lower.ends_with(".xlsx") {
        parse_excel_rows(data, false)?
    } else if lower.ends_with(".xls") {
        parse_excel_rows(data, true)?
    } else {
        parse_csv_rows(data)?
    };

    let mut total_rows = rows.len().saturating_sub(1) as i32;
    let date_hint = rows
        .first()
        .and_then(|header| header.get(4))
        .and_then(|h| extract_date_format_hint(h));

    let active_plans: Vec<MembershipPlan> = sqlx::query_as::<_, MembershipPlan>(
        "SELECT * FROM membership_plans WHERE is_active = true",
    )
    .fetch_all(&state.db)
    .await?;

    let mut imported = 0i32;
    let mut errors: Vec<ImportRowError> = Vec::new();

    for (i, cols) in rows.iter().enumerate().skip(1) {
        let get = |idx: usize| cols.get(idx).map(|s| s.trim()).unwrap_or("");
        let name = get(1).to_string();
        let phone: String = get(2).chars().filter(|c| c.is_ascii_digit()).collect();

        if name.is_empty() && phone.is_empty() {
            total_rows -= 1;
            continue;
        }

        match process_import_row(state, cols, &active_plans, date_hint.as_deref()).await {
            Ok(()) => imported += 1,
            Err(e) => errors.push(ImportRowError {
                row: (i + 1) as i32,
                name,
                phone,
                reason: strip_error_prefix(&e.to_string()),
            }),
        }
    }

    Ok(ImportResult {
        imported,
        skipped: total_rows - imported,
        total_rows,
        errors,
    })
}

async fn process_import_row(
    state: &Arc<AppState>,
    cols: &[String],
    active_plans: &[MembershipPlan],
    date_hint: Option<&str>,
) -> crate::error::Result<()> {
    let get = |idx: usize| cols.get(idx).map(|s| s.trim()).unwrap_or("");
    let name = get(1).to_string();
    let phone: String = get(2).chars().filter(|c| c.is_ascii_digit()).collect();
    let fees = parse_import_fees(get(3));
    let seat_number = normalize_seat_number(get(5));

    if name.is_empty() {
        return Err(AppError::BadRequest("Name is blank".into()));
    }
    if phone.is_empty() {
        return Err(AppError::BadRequest("Phone is blank".into()));
    }
    if seat_number.is_empty() {
        return Err(AppError::BadRequest("Seat is blank".into()));
    }

    let mut start_date = parse_import_date(get(4), date_hint)?;

    if active_plans.is_empty() {
        return Err(AppError::BadRequest("No active plans configured".into()));
    }
    let plan = active_plans
        .iter()
        .min_by(|a, b| (a.price - fees).abs().cmp(&(b.price - fees).abs()))
        .unwrap();

    let shift = if plan.plan_type == "FULL_DAY" { "FULL_DAY" } else { "MORNING" };

    // If the sheet's date is so far in the past the membership would already
    // be expired, start from today so the student appears active on the seat map.
    let today = chrono::Local::now().date_naive();
    if crate::services::membership::plan_end_date(start_date, plan.duration_days) < today {
        start_date = today;
    }

    let user_id = find_or_create_user_by_mobile(state, &name, &phone).await?;

    let req = CashMembershipRequest {
        user_id,
        plan_id: plan.id,
        shift: shift.to_string(),
        seat_number: Some(seat_number),
        start_date,
        amount: plan.price,
        pending_amount: Some(Decimal::ZERO),
        payment_mode: None, // bulk sheet imports are always treated as cash
        // Bulk imports have no admin present to review/collect a carried-over
        // balance, so any stale old dues found for this user are written off
        // rather than silently inflating the amount this row is recorded as paying.
        waive_old_dues: Some(true),
    };
    create_cash_membership(state, &req).await?;
    Ok(())
}

/// Idempotent find-or-create by mobile — re-importing an already-registered
/// phone number is a no-op success, matching Java's findOrCreateUser, rather
/// than the unique-constraint 409 a plain INSERT would raise.
async fn find_or_create_user_by_mobile(
    state: &Arc<AppState>,
    name: &str,
    mobile: &str,
) -> crate::error::Result<Uuid> {
    if let Some(id) = sqlx::query_scalar::<_, Uuid>("SELECT id FROM users WHERE mobile = $1")
        .bind(mobile)
        .fetch_optional(&state.db)
        .await?
    {
        return Ok(id);
    }
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO users (name, mobile, role, created_at) VALUES ($1, $2, 'STUDENT', NOW()) RETURNING id",
    )
    .bind(name.trim())
    .bind(mobile)
    .fetch_one(&state.db)
    .await?;
    Ok(id)
}

fn strip_error_prefix(msg: &str) -> String {
    for prefix in ["Not found: ", "Bad request: ", "Conflict: ", "Internal error: "] {
        if let Some(rest) = msg.strip_prefix(prefix) {
            return rest.to_string();
        }
    }
    msg.to_string()
}

fn parse_import_fees(raw: &str) -> Decimal {
    let cleaned: String = raw.chars().filter(|c| c.is_ascii_digit() || *c == '.').collect();
    if cleaned.is_empty() {
        Decimal::ZERO
    } else {
        cleaned.parse::<Decimal>().unwrap_or(Decimal::ZERO)
    }
}

/// Uppercase, strip whitespace/hyphens, then collapse a zero-padded numeric
/// suffix ("A007" -> "A7") — matches Java's `[A-Z]+0+(\d)` -> `$1$2` regex.
fn normalize_seat_number(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .to_uppercase()
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    let re = regex::Regex::new(r"([A-Z]+)0+(\d)").unwrap();
    re.replace(&cleaned, "$1$2").to_string()
}

fn parse_import_date(raw: &str, hint: Option<&str>) -> crate::error::Result<NaiveDate> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(chrono::Local::now().date_naive());
    }
    if let Some(fmt) = hint {
        if let Ok(d) = NaiveDate::parse_from_str(raw, fmt) {
            return Ok(d);
        }
    }
    for fmt in IMPORT_DATE_FORMATS {
        if let Ok(d) = NaiveDate::parse_from_str(raw, fmt) {
            return Ok(d);
        }
    }
    Err(AppError::BadRequest(format!("Cannot parse date: {raw}")))
}

/// Extracts a date pattern hinted in a header cell like `"Date (dd/MM/yyyy)"`,
/// translating the Java-style tokens to chrono's strftime specifiers.
/// Best-effort — falls back silently to `IMPORT_DATE_FORMATS` on any failure.
fn extract_date_format_hint(header_cell: &str) -> Option<String> {
    let open = header_cell.find('(')?;
    let close = header_cell.rfind(')')?;
    if close <= open {
        return None;
    }
    let pattern = header_cell[open + 1..close].trim();
    if pattern.is_empty() {
        return None;
    }
    Some(translate_java_date_pattern(pattern))
}

fn translate_java_date_pattern(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            'y' => {
                let start = i;
                while i < chars.len() && chars[i] == 'y' {
                    i += 1;
                }
                out.push_str(if i - start >= 4 { "%Y" } else { "%y" });
            }
            'M' => {
                while i < chars.len() && chars[i] == 'M' {
                    i += 1;
                }
                out.push_str("%m");
            }
            'd' => {
                while i < chars.len() && chars[i] == 'd' {
                    i += 1;
                }
                out.push_str("%d");
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    out
}

fn parse_csv_rows(data: &[u8]) -> crate::error::Result<Vec<Vec<String>>> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(data);

    reader
        .records()
        .map(|r| {
            r.map(|record| record.iter().map(|s| s.to_string()).collect())
                .map_err(|e| AppError::BadRequest(format!("Invalid CSV row: {e}")))
        })
        .collect()
}

fn parse_excel_rows(data: &[u8], is_xls: bool) -> crate::error::Result<Vec<Vec<String>>> {
    use calamine::Reader;

    let cursor = std::io::Cursor::new(data);
    let range = if is_xls {
        let mut wb = calamine::Xls::new(cursor)
            .map_err(|e| AppError::BadRequest(format!("Cannot read .xls file: {e:?}")))?;
        let sheet = wb
            .sheet_names()
            .into_iter()
            .next()
            .ok_or_else(|| AppError::BadRequest("Excel file has no sheets".into()))?;
        wb.worksheet_range(&sheet)
            .map_err(|e| AppError::BadRequest(format!("Cannot read sheet: {e:?}")))?
    } else {
        let mut wb = calamine::Xlsx::new(cursor)
            .map_err(|e| AppError::BadRequest(format!("Cannot read .xlsx file: {e:?}")))?;
        let sheet = wb
            .sheet_names()
            .into_iter()
            .next()
            .ok_or_else(|| AppError::BadRequest("Excel file has no sheets".into()))?;
        wb.worksheet_range(&sheet)
            .map_err(|e| AppError::BadRequest(format!("Cannot read sheet: {e:?}")))?
    };

    Ok(range
        .rows()
        .map(|row| row.iter().map(|cell| cell.to_string().trim().to_string()).collect())
        .collect())
}

// ── Seat map ──────────────────────────────────────────────────────────────────

pub async fn get_seat_map(
    state: &Arc<AppState>,
    shift: &str,
    date: NaiveDate,
) -> crate::error::Result<AdminSeatMapResponse> {
    use std::collections::HashMap;

    let seats = sqlx::query_as::<_, crate::models::seat::Seat>(
        "SELECT * FROM seats ORDER BY row_label, seat_index",
    )
    .fetch_all(&state.db)
    .await?;

    // FULL_DAY view shows all bookings; MORNING/EVENING views include FULL_DAY bookings too
    let shift_filters: Vec<String> = match shift {
        "MORNING" => vec!["MORNING".into(), "FULL_DAY".into()],
        "EVENING" => vec!["EVENING".into(), "FULL_DAY".into()],
        _ => vec!["MORNING".into(), "EVENING".into(), "FULL_DAY".into()],
    };

    // The second end_date condition closes the daily display gap between
    // midnight (when an ACTIVE membership becomes overdue) and the 5 AM
    // grace-transition cron actually running: an overdue-but-not-yet-graced
    // seat still shows occupied, but only when viewing *today* specifically
    // — this must never leak into legitimately future/past date views.
    // sb.end_date is reported separately from m.end_date because a GRACE membership's
    // seat_bookings.end_date is pushed to the far-future 9999-12-31 sentinel to hold the
    // seat indefinitely — the membership's real end_date is what expiry views must show.
    let occupants = sqlx::query_as::<_, (Uuid, String, Uuid, String, Option<String>, Option<String>, NaiveDate, NaiveDate, String, Option<Decimal>, Option<NaiveDate>)>(
        "SELECT sb.seat_id, sb.shift, u.id, u.name, u.mobile, u.gender, sb.end_date, m.end_date, m.status,
                (SELECT p.pending_amount FROM payments p
                 WHERE p.membership_id = m.id AND p.status = 'SUCCESS'
                 ORDER BY p.created_at DESC LIMIT 1) AS pending_amount,
                (SELECT MIN(fm.start_date) FROM memberships fm
                 WHERE fm.user_id = u.id AND fm.status != 'PENDING') AS first_membership_start
         FROM seat_bookings sb
         JOIN users u ON u.id = sb.user_id
         JOIN memberships m ON m.id = sb.membership_id
         WHERE sb.status = 'ACTIVE'
           AND sb.booking_date <= $1
           AND (
               sb.end_date >= $1
               OR (m.status IN ('ACTIVE', 'GRACE') AND $1 = CURRENT_DATE AND m.end_date < CURRENT_DATE)
           )
           AND sb.shift = ANY($2)",
    )
    .bind(date)
    .bind(&shift_filters)
    .fetch_all(&state.db)
    .await?;

    let occupant_map: HashMap<Uuid, (Uuid, String, Option<String>, Option<String>, String, NaiveDate, String, Option<Decimal>, Option<NaiveDate>)> = occupants
        .into_iter()
        .map(|(seat_id, sb_shift, student_id, name, mobile, gender, _sb_end, membership_end, m_status, pending_amount, first_start)| {
            (seat_id, (student_id, name, mobile, gender, sb_shift, membership_end, m_status, pending_amount, first_start))
        })
        .collect();

    // The "other" (non-viewed) shift's occupied seats — only fetched when
    // viewing a single shift, to power a UI hint ("this seat is booked for
    // the other shift too") without disturbing the primary is_occupied/counts
    // logic above, which must stay exactly as it was.
    let other_shift: Option<&str> = match shift {
        "MORNING" => Some("EVENING"),
        "EVENING" => Some("MORNING"),
        _ => None,
    };

    let other_shift_seat_ids: std::collections::HashSet<Uuid> = if let Some(other) = other_shift {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT sb.seat_id FROM seat_bookings sb
             JOIN memberships m ON m.id = sb.membership_id
             WHERE sb.status = 'ACTIVE'
               AND sb.booking_date <= $1
               AND (
                   sb.end_date >= $1
                   OR (m.status IN ('ACTIVE', 'GRACE') AND $1 = CURRENT_DATE AND m.end_date < CURRENT_DATE)
               )
               AND sb.shift = $2",
        )
        .bind(date)
        .bind(other)
        .fetch_all(&state.db)
        .await?
        .into_iter()
        .collect()
    } else {
        std::collections::HashSet::new()
    };

    let grace_days = settings::grace_days(state).await;

    let mut seats_by_row: HashMap<String, Vec<SeatMapSeat>> = HashMap::new();
    let mut occupied_count = 0i64;
    let mut blocked_count = 0i64;
    let total = seats.len() as i64;

    for seat in seats {
        let occ = occupant_map.get(&seat.id);
        let is_occupied = occ.is_some();
        if is_occupied {
            occupied_count += 1;
        } else if !seat.is_active {
            blocked_count += 1;
        }
        let map_seat = SeatMapSeat {
            seat_number: seat.seat_number.clone(),
            is_occupied,
            is_active: seat.is_active,
            student_id: occ.map(|(id, _, _, _, _, _, _, _, _)| *id),
            student_name: occ.map(|(_, n, _, _, _, _, _, _, _)| n.clone()),
            student_mobile: occ.and_then(|(_, _, m, _, _, _, _, _, _)| m.clone()),
            student_gender: occ.and_then(|(_, _, _, g, _, _, _, _, _)| g.clone()),
            shift: occ.map(|(_, _, _, _, s, _, _, _, _)| s.clone()),
            membership_end: occ.map(|(_, _, _, _, _, e, _, _, _)| *e),
            other_shift_occupied: !is_occupied && other_shift_seat_ids.contains(&seat.id),
            display_status: occ.map(|(_, _, _, _, _, end, status, pending, _)| {
                crate::services::membership::resolve_display_status(
                    Some(status),
                    Some(*end),
                    *pending,
                    None,
                    grace_days,
                )
                .to_string()
            }),
            pending_amount: occ.and_then(|(_, _, _, _, _, _, _, pending, _)| *pending),
            first_membership_start: occ.and_then(|(_, _, _, _, _, _, _, _, first)| *first),
        };
        seats_by_row
            .entry(seat.row_label.clone())
            .or_default()
            .push(map_seat);
    }

    Ok(AdminSeatMapResponse {
        shift: shift.to_string(),
        date,
        seats_by_row,
        occupied_seats: occupied_count,
        available_seats: total - occupied_count - blocked_count,
        total_seats: total,
    })
}

/// Admin-only manual block/unblock of a physical seat, independent of any
/// booking — reuses `seats.is_active`, the same flag `book_seat` and the
/// admin seat-change/swap flows already require to be true, so a blocked
/// seat is immediately unbookable everywhere without any extra checks.
pub async fn set_seat_active(
    state: &Arc<AppState>,
    seat_number: &str,
    is_active: bool,
) -> crate::error::Result<()> {
    let seat = sqlx::query_as::<_, crate::models::seat::Seat>(
        "SELECT * FROM seats WHERE seat_number = $1",
    )
    .bind(seat_number)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Seat {seat_number} not found")))?;

    if !is_active {
        let occupied: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM seat_bookings sb
                WHERE sb.seat_id = $1
                  AND sb.status = 'ACTIVE'
                  AND sb.booking_date <= CURRENT_DATE
                  AND sb.end_date >= CURRENT_DATE
             )",
        )
        .bind(seat.id)
        .fetch_one(&state.db)
        .await?;
        if occupied {
            return Err(AppError::Conflict(format!(
                "Seat {seat_number} is currently occupied and cannot be made unavailable"
            )));
        }
    }

    sqlx::query("UPDATE seats SET is_active = $2 WHERE id = $1")
        .bind(seat.id)
        .bind(is_active)
        .execute(&state.db)
        .await?;

    let today = chrono::Local::now().date_naive();
    crate::services::seat::invalidate_seat_cache(state, "FULL_DAY", today, today + chrono::Duration::days(60)).await;

    Ok(())
}

/// History of every non-abandoned booking a physical seat has ever had.
///
/// Sourced from `seat_bookings` (keyed by the physical `seat_id`), not
/// `memberships.seat_number` — the latter is mutated in place by
/// `change_membership_seat`, so a student moved off this seat via admin
/// "Change Seat" would otherwise vanish from its history entirely once
/// their membership's `seat_number` column pointed elsewhere.
///
/// `end_date` is clamped to the day before the next booking on this same
/// seat/shift begins, when that's earlier than the booking's own stored
/// `end_date`. A booking released early (e.g. via admin "Release Seat")
/// keeps its original, un-shortened `end_date` in the DB — without this
/// clamp, a released booking's row would visually overlap whoever the seat
/// was actually reassigned to.
pub async fn get_seat_history(
    state: &Arc<AppState>,
    seat_number: &str,
) -> crate::error::Result<Vec<SeatHistoryEntryDto>> {
    sqlx::query_as::<_, SeatHistoryEntryDto>(
        r#"SELECT sb.membership_id, u.name AS student_name, u.mobile AS student_mobile,
                  sb.shift, sb.booking_date AS start_date,
                  LEAST(sb.end_date, COALESCE(next_booking.booking_date - 1, sb.end_date)) AS end_date,
                  m.status, s.seat_number, mp.name AS plan_name
           FROM seat_bookings sb
           JOIN seats s ON s.id = sb.seat_id
           JOIN memberships m ON m.id = sb.membership_id
           JOIN users u ON u.id = sb.user_id
           LEFT JOIN membership_plans mp ON mp.id = m.plan_id
           LEFT JOIN LATERAL (
               SELECT MIN(sb2.booking_date) AS booking_date
               FROM seat_bookings sb2
               WHERE sb2.seat_id = sb.seat_id
                 AND sb2.id != sb.id
                 AND sb2.booking_date > sb.booking_date
                 AND (sb2.shift = sb.shift OR sb2.shift = 'FULL_DAY' OR sb.shift = 'FULL_DAY')
           ) next_booking ON true
           WHERE s.seat_number = $1
             AND m.status NOT IN ('PENDING', 'CANCELLED')
           ORDER BY sb.booking_date DESC"#,
    )
    .bind(seat_number)
    .fetch_all(&state.db)
    .await
    .map_err(AppError::Database)
}

/// Same shape, scoped to one student — backs the Student Detail page's
/// seat-history section.
pub async fn get_student_seat_history(
    state: &Arc<AppState>,
    user_id: Uuid,
) -> crate::error::Result<Vec<SeatHistoryEntryDto>> {
    sqlx::query_as::<_, SeatHistoryEntryDto>(
        r#"SELECT m.id AS membership_id, u.name AS student_name, u.mobile AS student_mobile,
                  m.shift, m.start_date, m.end_date, m.status,
                  m.seat_number, mp.name AS plan_name
           FROM memberships m
           JOIN users u ON u.id = m.user_id
           LEFT JOIN membership_plans mp ON mp.id = m.plan_id
           WHERE m.user_id = $1
             AND m.status NOT IN ('PENDING', 'CANCELLED')
           ORDER BY m.start_date DESC"#,
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await
    .map_err(AppError::Database)
}

// ── Memberships ───────────────────────────────────────────────────────────────

pub async fn get_expiring_memberships(
    state: &Arc<AppState>,
    days: i32,
) -> crate::error::Result<Vec<ExpiringMembershipItem>> {
    sqlx::query_as::<_, ExpiringMembershipItem>(
        r#"SELECT u.id, u.name, u.mobile, u.email,
                  COALESCE(m.seat_number, (
                      SELECT s.seat_number FROM seat_bookings sb
                      JOIN seats s ON s.id = sb.seat_id
                      WHERE sb.membership_id = m.id AND sb.status = 'ACTIVE'
                      LIMIT 1
                  )) AS seat_number,
                  m.end_date AS membership_end,
                  (m.end_date - CURRENT_DATE)::int AS days_remaining
           FROM memberships m
           JOIN users u ON u.id = m.user_id
           WHERE m.status = 'ACTIVE'
             AND m.end_date BETWEEN CURRENT_DATE AND CURRENT_DATE + ($1 || ' days')::INTERVAL
           ORDER BY m.end_date"#,
    )
    .bind(days.to_string())
    .fetch_all(&state.db)
    .await
    .map_err(AppError::Database)
}

/// `sent_by` is the triggering admin's name, for the notification log.
pub async fn send_renewal_reminders(
    state: &Arc<AppState>,
    user_ids: Option<Vec<Uuid>>,
    sent_by: &str,
) -> crate::error::Result<i64> {
    // Treat empty vec the same as None (send to all) — matches frontend behaviour
    let user_ids = user_ids.filter(|v| !v.is_empty());

    // This is the manual admin override, not the scheduler — it intentionally
    // ignores `reminder_sent` (empty/no ids sends to everyone expiring within
    // 7 days regardless of the flag, matching Java's `sendBulkReminders`) and
    // never sets `reminder_sent` itself; only the daily scheduler job does.
    let rows: Vec<(Uuid, Uuid, String, Option<String>, Option<String>, NaiveDate)> = if let Some(ids) = &user_ids {
        sqlx::query_as(
            "SELECT m.id, u.id, u.name, u.mobile, u.email, m.end_date
             FROM memberships m JOIN users u ON u.id = m.user_id
             WHERE m.status = 'ACTIVE' AND m.user_id = ANY($1::uuid[])",
        )
        .bind(ids)
        .fetch_all(&state.db)
        .await?
    } else {
        sqlx::query_as(
            "SELECT m.id, u.id, u.name, u.mobile, u.email, m.end_date
             FROM memberships m JOIN users u ON u.id = m.user_id
             WHERE m.status = 'ACTIVE'
               AND m.end_date BETWEEN CURRENT_DATE AND CURRENT_DATE + INTERVAL '7 days'",
        )
        .fetch_all(&state.db)
        .await?
    };

    let mut count = 0i64;
    let today = chrono::Local::now().date_naive();

    for (_mid, user_id, name, mobile, email, end_date) in &rows {
        let days_left = (*end_date - today).num_days().max(0);
        let s = state.clone();
        let meta = LogMeta::manual(*user_id, nlog::RENEWAL_REMINDER, sent_by);
        let n = name.clone();
        let m = mobile.clone();
        let e = email.clone();
        let ed = *end_date;
        tokio::spawn(async move {
            notification::send_renewal_reminder(&s, &meta, &n, m.as_deref(), e.as_deref(), days_left, ed).await;
        });
        count += 1;
    }

    notify_admin_reminders_sent(state, count).await;

    Ok(count)
}

async fn notify_admin_reminders_sent(state: &Arc<AppState>, count: i64) {
    if count == 0 {
        return;
    }
    let admin_msg = format!(
        "Renewal Reminders Sent! {count} student(s) notified about upcoming membership expiry."
    );
    if !state.config.admin_whatsapp.is_empty() {
        notification::send_whatsapp_to(state, &state.config.admin_whatsapp.clone(), &admin_msg).await;
    }
    notification::send_email_to(
        state,
        &state.config.admin_email.clone(),
        &format!("Renewal Reminders Sent — {count} student(s)"),
        &admin_msg,
    ).await;
}

/// Automatic daily reminder run (see `run_expiry_reminder_job`). Unlike
/// `send_renewal_reminders` above (the admin manual/bulk-send button, which
/// always sends to everyone expiring within 7 days, ignoring `reminder_sent`
/// — matches Java's `sendBulkReminders`), this only fires at the 7-day and
/// 3-day checkpoints and sets `reminder_sent` right after sending so the
/// same membership is never reminded twice by the unattended scheduler.
/// Mirrors Java's `ExpiryReminderScheduler.sendExpiryReminders`.
async fn send_scheduled_renewal_reminders(state: &Arc<AppState>) -> crate::error::Result<i64> {
    let rows: Vec<(Uuid, Uuid, String, Option<String>, Option<String>, NaiveDate)> = sqlx::query_as(
        "SELECT m.id, u.id, u.name, u.mobile, u.email, m.end_date
         FROM memberships m JOIN users u ON u.id = m.user_id
         WHERE m.status = 'ACTIVE'
           AND m.reminder_sent = false
           AND m.end_date BETWEEN CURRENT_DATE AND CURRENT_DATE + INTERVAL '7 days'",
    )
    .fetch_all(&state.db)
    .await?;

    let mut count = 0i64;
    let today = chrono::Local::now().date_naive();

    for (mid, user_id, name, mobile, email, end_date) in &rows {
        let days_left = (*end_date - today).num_days();
        if days_left != 7 && days_left != 3 {
            continue;
        }

        sqlx::query("UPDATE memberships SET reminder_sent = true WHERE id = $1")
            .bind(mid)
            .execute(&state.db)
            .await?;

        let s = state.clone();
        let meta = LogMeta::auto(*user_id, nlog::RENEWAL_REMINDER);
        let n = name.clone();
        let m = mobile.clone();
        let e = email.clone();
        let ed = *end_date;
        tokio::spawn(async move {
            notification::send_renewal_reminder(&s, &meta, &n, m.as_deref(), e.as_deref(), days_left, ed).await;
        });
        count += 1;
    }

    notify_admin_reminders_sent(state, count).await;

    Ok(count)
}

pub async fn get_orphaned_seats(
    state: &Arc<AppState>,
) -> crate::error::Result<Vec<OrphanedSeatItem>> {
    sqlx::query_as::<_, OrphanedSeatItem>(
        r#"SELECT u.id, u.name, u.mobile, m.id AS membership_id, m.end_date AS membership_end
           FROM memberships m
           JOIN users u ON u.id = m.user_id
           WHERE m.status IN ('ACTIVE', 'GRACE')
             AND NOT EXISTS (
                 SELECT 1 FROM seat_bookings sb
                 WHERE sb.membership_id = m.id AND sb.status = 'ACTIVE'
             )
           ORDER BY m.end_date"#,
    )
    .fetch_all(&state.db)
    .await
    .map_err(AppError::Database)
}

pub async fn get_grace_dues_students(
    state: &Arc<AppState>,
) -> crate::error::Result<Vec<GraceDuesStudentItem>> {
    sqlx::query_as::<_, GraceDuesStudentItem>(
        r#"SELECT u.id, u.name, u.mobile, u.email,
                  COALESCE(m.seat_number, (
                      SELECT s.seat_number FROM seat_bookings sb
                      JOIN seats s ON s.id = sb.seat_id
                      WHERE sb.membership_id = m.id AND sb.status = 'ACTIVE'
                      LIMIT 1
                  )) AS seat_number,
                  m.end_date AS membership_end,
                  COALESCE(m.dues_amount, 0) AS dues_amount
           FROM memberships m
           JOIN users u ON u.id = m.user_id
           WHERE m.status = 'GRACE'
           ORDER BY m.end_date"#,
    )
    .fetch_all(&state.db)
    .await
    .map_err(AppError::Database)
}

/// Kicks off grace-dues reminders and returns as soon as the recipient list
/// is known — the actual WhatsApp/email sends run in spawned background
/// tasks (each recording its outcome via `reminder_jobs::record_result`)
/// rather than being awaited here. With enough GRACE students this loop
/// used to run past the frontend's 30s axios timeout (each recipient costs
/// up to two sequential, un-timed-out external HTTP calls), which surfaced
/// to the admin as "Failed to send grace dues reminders" even though the
/// backend eventually finished sending. The returned job id (surfaced via
/// `reminder_jobs::get_latest_jobs`) is what the admin panel polls to show
/// the actual completion status once every task finishes.
pub async fn send_grace_dues_reminders(
    state: &Arc<AppState>,
    user_ids: Option<Vec<Uuid>>,
    sent_by: &str,
) -> crate::error::Result<i64> {
    let ids_filter = user_ids.filter(|v| !v.is_empty());

    let rows: Vec<(Uuid, Uuid, String, Option<String>, Option<String>, Decimal)> = if let Some(ref ids) = ids_filter {
        sqlx::query_as(
            "SELECT u.id, m.id, u.name, u.mobile, u.email, COALESCE(m.dues_amount, 0)
             FROM memberships m JOIN users u ON u.id = m.user_id
             WHERE m.status = 'GRACE' AND u.id = ANY($1)",
        )
        .bind(ids)
        .fetch_all(&state.db)
        .await?
    } else {
        sqlx::query_as(
            "SELECT u.id, m.id, u.name, u.mobile, u.email, COALESCE(m.dues_amount, 0)
             FROM memberships m JOIN users u ON u.id = m.user_id
             WHERE m.status = 'GRACE'",
        )
        .fetch_all(&state.db)
        .await?
    };

    let count = rows.len() as i64;
    let job_id = reminder_jobs::create_job(state, reminder_jobs::GRACE_DUES, count).await?;

    let setting = settings::setting_for(state, "GRACE_DUES_REMINDER").await;
    let app_settings = settings::get_app_settings(state).await.ok();
    let upi_id = app_settings.as_ref().and_then(|s| s.upi_id.clone()).filter(|v| !v.is_empty());
    let payee_name = settings::upi_payee_name(app_settings.as_ref());

    for (user_id, membership_id, name, mobile, email, dues) in rows {
        let state = state.clone();
        let setting = setting.clone();
        let upi_id = upi_id.clone();
        let payee_name = payee_name.clone();
        let meta = LogMeta::manual(user_id, nlog::GRACE_DUES_REMINDER, sent_by);
        tokio::spawn(async move {
            let ok = send_one_grace_dues_reminder(
                &state, &meta, membership_id, &name, mobile.as_deref(), email.as_deref(), dues,
                &setting, upi_id.as_deref(), &payee_name,
            ).await;
            reminder_jobs::record_result(&state, job_id, ok).await;
        });
    }

    notify_admin_grace_reminders_sent(state, count).await;

    Ok(count)
}

/// Shared by the admin manual bulk-send (`send_grace_dues_reminders`) and the
/// automatic scheduled job (`send_scheduled_grace_dues_reminders`) so both
/// build the exact same message + UPI pay link instead of duplicating it.
async fn send_one_grace_dues_reminder(
    state: &Arc<AppState>,
    meta: &LogMeta,
    membership_id: Uuid,
    name: &str,
    mobile: Option<&str>,
    email: Option<&str>,
    dues: Decimal,
    setting: &crate::models::settings::NotificationSettingDto,
    upi_id: Option<&str>,
    payee_name: &str,
) -> bool {
    let mut text = format!(
        "Grace Period Reminder - Hi {name}, your library membership is in its grace period with Rs.{dues:.0} \
in outstanding dues. Please clear your dues soon to avoid losing your seat. - Target Zone Library Team"
    );
    if let Some(vpa) = upi_id {
        let payload = upi_pay::PayLinkPayload {
            user_id: meta.user_id,
            claim_type: Some("DUES".to_string()),
            membership_id: Some(membership_id),
            amount: dues,
            vpa: vpa.to_string(),
            payee_name: payee_name.to_string(),
            note: format!("Grace dues - {name}"),
        };
        if let Ok(link) = upi_pay::create_pay_link(state, &payload).await {
            text.push_str(&format!("\n\nPay via UPI: {link}"));
        }
    }
    let msg = settings::apply_hindi(&text, setting, true);
    if setting.send_to_student {
        notification::send_direct_message_result(state, meta, mobile, email, &msg).await
    } else {
        true
    }
}

async fn notify_admin_grace_reminders_sent(state: &Arc<AppState>, count: i64) {
    if count == 0 {
        return;
    }
    let admin_msg = format!("Grace Dues Reminders Sent! {count} student(s) notified about grace-period dues.");
    if !state.config.admin_whatsapp.is_empty() {
        notification::send_whatsapp_to(state, &state.config.admin_whatsapp.clone(), &admin_msg).await;
    }
    notification::send_email_to(
        state,
        &state.config.admin_email.clone(),
        &format!("Grace Dues Reminders Sent — {count} student(s)"),
        &admin_msg,
    ).await;
}

/// Whether a GRACE membership should get the automatic recurring dues
/// reminder today, given how many days it's been since grace began: day 1,
/// then every 3rd day after (3, 6, 9, ...). The one-time "you're now in
/// grace" alert already covers day 0, so this starts at day 1.
fn grace_reminder_due(days_since_grace: i64) -> bool {
    days_since_grace == 1 || (days_since_grace >= 3 && days_since_grace % 3 == 0)
}

/// Automatic recurring grace-dues reminder (see `run_grace_dues_reminder_job`).
/// Unlike `send_grace_dues_reminders` above (the admin manual/bulk-send
/// button, which unconditionally messages every GRACE student on every call),
/// this only fires on the `grace_reminder_due` checkpoints. `memberships.end_date`
/// doubles as "date grace began" here — it's left untouched by both GRACE-entry
/// paths (`mark_expired_and_start_grace`, `mark_membership_grace`) for as long
/// as the membership stays GRACE, matching the same days-since-end_date basis
/// `resolve_display_status` already uses for the GRACE/GRACE_OVERDUE split.
/// Known accepted gap: an admin editing a GRACE membership's end_date via
/// `update_membership_plan` (which doesn't gate on status) would shift this
/// checkpoint math — not guarded against, same spirit as other documented
/// gaps in this file.
pub async fn send_scheduled_grace_dues_reminders(state: &Arc<AppState>) -> crate::error::Result<i64> {
    let rows: Vec<(Uuid, Uuid, String, Option<String>, Option<String>, Decimal, NaiveDate)> = sqlx::query_as(
        "SELECT u.id, m.id, u.name, u.mobile, u.email, COALESCE(m.dues_amount, 0), m.end_date
         FROM memberships m JOIN users u ON u.id = m.user_id
         WHERE m.status = 'GRACE'",
    )
    .fetch_all(&state.db)
    .await?;

    let today = chrono::Local::now().date_naive();
    let due: Vec<_> = rows
        .into_iter()
        .filter(|(_, _, _, _, _, _, end_date)| grace_reminder_due((today - *end_date).num_days()))
        .collect();

    let count = due.len() as i64;
    let setting = settings::setting_for(state, "GRACE_DUES_REMINDER").await;
    let app_settings = settings::get_app_settings(state).await.ok();
    let upi_id = app_settings.as_ref().and_then(|s| s.upi_id.clone()).filter(|v| !v.is_empty());
    let payee_name = settings::upi_payee_name(app_settings.as_ref());
    for (user_id, membership_id, name, mobile, email, dues, _end_date) in &due {
        send_one_grace_dues_reminder(
            state, &LogMeta::auto(*user_id, nlog::GRACE_DUES_REMINDER), *membership_id, name,
            mobile.as_deref(), email.as_deref(), *dues, &setting, upi_id.as_deref(), &payee_name,
        ).await;
    }

    notify_admin_grace_reminders_sent(state, count).await;

    Ok(count)
}

pub async fn run_grace_dues_reminder_job(state: Arc<AppState>) {
    tracing::info!("Running grace dues reminder scheduler job");
    match send_scheduled_grace_dues_reminders(&state).await {
        Ok(n) => tracing::info!("Sent {n} grace dues reminders"),
        Err(e) => tracing::error!("Grace dues reminder job error: {e}"),
    }
}

#[cfg(test)]
mod grace_reminder_tests {
    use super::grace_reminder_due;

    #[test]
    fn day_zero_is_not_due() {
        assert!(!grace_reminder_due(0));
    }

    #[test]
    fn day_one_is_due() {
        assert!(grace_reminder_due(1));
    }

    #[test]
    fn day_two_is_not_due() {
        assert!(!grace_reminder_due(2));
    }

    #[test]
    fn day_three_is_due() {
        assert!(grace_reminder_due(3));
    }

    #[test]
    fn day_four_and_five_are_not_due() {
        assert!(!grace_reminder_due(4));
        assert!(!grace_reminder_due(5));
    }

    #[test]
    fn day_six_and_nine_are_due() {
        assert!(grace_reminder_due(6));
        assert!(grace_reminder_due(9));
    }
}

/// Builds and sends one pending-fee reminder (with UPI pay link when
/// configured), reporting whether delivery actually succeeded — shared by
/// `send_pending_fee_reminders`'s spawned per-recipient tasks.
async fn send_one_pending_fee_reminder(
    state: &Arc<AppState>,
    meta: &LogMeta,
    name: &str,
    mobile: Option<&str>,
    email: Option<&str>,
    amount: Decimal,
    upi_id: Option<&str>,
    payee_name: &str,
) -> bool {
    let mut msg = format!(
        "Pending Fee Reminder - Hi {name}, you have a pending library fee of Rs.{amount:.0}. \
Please visit the library or contact us to clear your dues. - Target Zone Library Team"
    );
    if let Some(vpa) = upi_id {
        let payload = upi_pay::PayLinkPayload {
            user_id: meta.user_id,
            claim_type: Some("PENDING_FEE".to_string()),
            membership_id: None,
            amount,
            vpa: vpa.to_string(),
            payee_name: payee_name.to_string(),
            note: format!("Pending fee - {name}"),
        };
        if let Ok(link) = upi_pay::create_pay_link(state, &payload).await {
            msg.push_str(&format!("\n\nPay via UPI: {link}"));
        }
    }
    notification::send_direct_message_result(state, meta, mobile, email, &msg).await
}

/// Students owing less than this (₹) are skipped by the automatic recurring
/// reminder and the bulk "Send to All" — not worth nagging over small change.
/// An admin explicitly picking a student still sends regardless of amount.
const MIN_PENDING_FEE_REMINDER_AMOUNT: i64 = 100;

pub async fn send_pending_fee_reminders(
    state: &Arc<AppState>,
    user_ids: Option<Vec<Uuid>>,
    sent_by: &str,
) -> crate::error::Result<i64> {
    // Treat empty vec the same as None (send to all) — matches frontend behaviour
    let ids = user_ids.filter(|v| !v.is_empty());

    let rows: Vec<(Uuid, String, Option<String>, Option<String>, Option<Decimal>)> = if let Some(ref ids) = ids {
        sqlx::query_as(
            "SELECT u.id, u.name, u.mobile, u.email, SUM(p.pending_amount)
             FROM users u JOIN payments p ON p.user_id = u.id
             WHERE p.pending_amount > 0 AND p.status = 'SUCCESS'
               AND u.id = ANY($1)
             GROUP BY u.id, u.name, u.mobile, u.email",
        )
        .bind(ids)
        .fetch_all(&state.db)
        .await?
    } else {
        // "Send to All" — must mirror get_pending_fees' released-student
        // exclusion, since this branch re-queries independently rather than
        // trusting an admin-picked id list (see comment there).
        sqlx::query_as(
            "SELECT u.id, u.name, u.mobile, u.email, SUM(p.pending_amount)
             FROM users u
             JOIN payments p ON p.user_id = u.id
             LEFT JOIN LATERAL (
                 SELECT status FROM memberships
                 WHERE user_id = u.id AND status != 'PENDING'
                 ORDER BY
                     CASE WHEN status = 'GRACE' THEN 0 WHEN status = 'ACTIVE' THEN 1 ELSE 2 END,
                     CASE WHEN status IN ('ACTIVE', 'GRACE') THEN end_date END DESC,
                     created_at DESC
                 LIMIT 1
             ) m ON true
             WHERE p.pending_amount > 0 AND p.status = 'SUCCESS'
               AND (m.status IS NULL OR m.status != 'EXPIRED')
             GROUP BY u.id, u.name, u.mobile, u.email
             HAVING SUM(p.pending_amount) >= $1",
        )
        .bind(Decimal::from(MIN_PENDING_FEE_REMINDER_AMOUNT))
        .fetch_all(&state.db)
        .await?
    };

    let count = rows.len() as i64;
    let job_id = reminder_jobs::create_job(state, reminder_jobs::PENDING_FEE, count).await?;

    let app_settings = settings::get_app_settings(state).await.ok();
    let upi_id = app_settings.as_ref().and_then(|s| s.upi_id.clone()).filter(|v| !v.is_empty());
    let payee_name = settings::upi_payee_name(app_settings.as_ref());
    for (user_id, name, mobile, email, pending) in rows {
        let amount = pending.unwrap_or_default();
        let state = state.clone();
        let upi_id = upi_id.clone();
        let payee_name = payee_name.clone();
        let meta = LogMeta::manual(user_id, nlog::PENDING_FEE_REMINDER, sent_by);
        tokio::spawn(async move {
            let ok = send_one_pending_fee_reminder(
                &state, &meta, &name, mobile.as_deref(), email.as_deref(), amount,
                upi_id.as_deref(), &payee_name,
            ).await;
            reminder_jobs::record_result(&state, job_id, ok).await;
        });
    }

    notify_admin_pending_fee_reminders_sent(state, count).await;

    Ok(count)
}

async fn notify_admin_pending_fee_reminders_sent(state: &Arc<AppState>, count: i64) {
    if count == 0 {
        return;
    }
    let admin_msg = format!(
        "Pending Fee Reminders Sent! {count} student(s) notified about outstanding dues."
    );
    if !state.config.admin_whatsapp.is_empty() {
        notification::send_whatsapp_to(state, &state.config.admin_whatsapp.clone(), &admin_msg).await;
    }
    notification::send_email_to(
        state,
        &state.config.admin_email.clone(),
        &format!("Pending Fee Reminders Sent — {count} student(s)"),
        &admin_msg,
    ).await;
}

/// Whether a student with pending fees should get the automatic recurring
/// reminder today, given how many days it's been since their oldest
/// still-pending payment: every 4th day (4, 8, 12, ...) until cleared. Day 0
/// is skipped — that's the day the admin just recorded the partial payment.
fn pending_fee_reminder_due(days_since_payment: i64) -> bool {
    days_since_payment >= 4 && days_since_payment % 4 == 0
}

/// Automatic recurring pending-fee reminder (see `run_pending_fee_reminder_job`).
/// Unlike `send_pending_fee_reminders` above (the admin manual/bulk-send
/// button, which messages every pending-fee student on every call), this only
/// fires on the `pending_fee_reminder_due` checkpoints, counted from the IST
/// date of the student's oldest payment that still has a `pending_amount`.
/// Same released-student exclusion as the manual "Send to All" and
/// `get_pending_fees`, and gated on the PENDING_FEE_REMINDER setting's
/// send-to-student toggle so it can be switched off from Settings. Sends
/// sequentially, like the scheduled grace-dues job, to stay well under
/// WhatsApp rate limits.
pub async fn send_scheduled_pending_fee_reminders(state: &Arc<AppState>) -> crate::error::Result<i64> {
    let setting = settings::setting_for(state, "PENDING_FEE_REMINDER").await;
    if !setting.send_to_student {
        return Ok(0);
    }

    let rows: Vec<(Uuid, String, Option<String>, Option<String>, Option<Decimal>, NaiveDate)> = sqlx::query_as(
        "SELECT u.id, u.name, u.mobile, u.email, SUM(p.pending_amount),
                (MIN(p.created_at) + INTERVAL '5 hours 30 minutes')::date
         FROM users u
         JOIN payments p ON p.user_id = u.id
         LEFT JOIN LATERAL (
             SELECT status FROM memberships
             WHERE user_id = u.id AND status != 'PENDING'
             ORDER BY
                 CASE WHEN status = 'GRACE' THEN 0 WHEN status = 'ACTIVE' THEN 1 ELSE 2 END,
                 CASE WHEN status IN ('ACTIVE', 'GRACE') THEN end_date END DESC,
                 created_at DESC
             LIMIT 1
         ) m ON true
         WHERE p.pending_amount > 0 AND p.status = 'SUCCESS'
           AND (m.status IS NULL OR m.status != 'EXPIRED')
         GROUP BY u.id, u.name, u.mobile, u.email
         HAVING SUM(p.pending_amount) >= $1",
    )
    .bind(Decimal::from(MIN_PENDING_FEE_REMINDER_AMOUNT))
    .fetch_all(&state.db)
    .await?;

    let today = chrono::Local::now().date_naive();
    let due: Vec<_> = rows
        .into_iter()
        .filter(|(.., since)| pending_fee_reminder_due((today - *since).num_days()))
        .collect();

    let count = due.len() as i64;
    let app_settings = settings::get_app_settings(state).await.ok();
    let upi_id = app_settings.as_ref().and_then(|s| s.upi_id.clone()).filter(|v| !v.is_empty());
    let payee_name = settings::upi_payee_name(app_settings.as_ref());
    for (user_id, name, mobile, email, pending, _since) in &due {
        send_one_pending_fee_reminder(
            state, &LogMeta::auto(*user_id, nlog::PENDING_FEE_REMINDER), name,
            mobile.as_deref(), email.as_deref(), pending.unwrap_or_default(),
            upi_id.as_deref(), &payee_name,
        ).await;
    }

    notify_admin_pending_fee_reminders_sent(state, count).await;

    Ok(count)
}

pub async fn run_pending_fee_reminder_job(state: Arc<AppState>) {
    tracing::info!("Running pending fee reminder scheduler job");
    match send_scheduled_pending_fee_reminders(&state).await {
        Ok(n) => tracing::info!("Sent {n} pending fee reminders"),
        Err(e) => tracing::error!("Pending fee reminder job error: {e}"),
    }
}

#[cfg(test)]
mod pending_fee_reminder_tests {
    use super::pending_fee_reminder_due;

    #[test]
    fn first_reminder_on_day_four() {
        assert!(!pending_fee_reminder_due(0));
        assert!(!pending_fee_reminder_due(1));
        assert!(!pending_fee_reminder_due(3));
        assert!(pending_fee_reminder_due(4));
    }

    #[test]
    fn repeats_every_four_days() {
        assert!(!pending_fee_reminder_due(5));
        assert!(!pending_fee_reminder_due(7));
        assert!(pending_fee_reminder_due(8));
        assert!(pending_fee_reminder_due(12));
        assert!(pending_fee_reminder_due(116));
    }
}

pub async fn send_direct_message(
    state: &Arc<AppState>,
    user_id: Uuid,
    message: &str,
    sent_by: &str,
) -> crate::error::Result<()> {
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("User not found".into()))?;

    notification::send_direct_message(
        state, &LogMeta::manual(user_id, nlog::DIRECT_MESSAGE, sent_by),
        user.mobile.as_deref(), user.email.as_deref(), message,
    ).await;
    Ok(())
}

/// Re-sends the student's most recent successful payment receipt on demand
/// (admin "Send Payment Receipt" action) — same PDF/WhatsApp-template pipeline
/// `clear_pending_fees`/`create_membership` fire automatically after a payment.
pub async fn send_latest_receipt(state: &Arc<AppState>, user_id: Uuid, sent_by: &str) -> crate::error::Result<()> {
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("User not found".into()))?;
    if user.mobile.is_none() {
        return Err(AppError::BadRequest("Student has no mobile number on file".into()));
    }

    let payment = sqlx::query_as::<_, crate::models::membership::Payment>(
        "SELECT * FROM payments WHERE user_id = $1 AND status = 'SUCCESS' AND payment_gateway IS DISTINCT FROM 'ADJUSTMENT' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| AppError::BadRequest("No payment records found for this student".into()))?;

    let membership = crate::services::membership::find_current_membership(state, user_id).await?;

    let receipt_event = notification::PaymentReceiptInfo {
        user_id,
        user_name: user.name.clone(),
        user_mobile: user.mobile.clone(),
        user_email: user.email.clone(),
        invoice_id: payment.invoice_id.clone().unwrap_or_default(),
        amount_paid: payment.amount,
        amount_pending: payment.pending_amount.unwrap_or_default(),
        plan_name: membership.as_ref().map(|m| m.plan_name.clone()).unwrap_or_default(),
        seat_number: membership.as_ref().and_then(|m| m.seat_number.clone()),
        valid_upto: membership.as_ref().map(|m| m.end_date),
        payment_method: payment.payment_gateway.clone().unwrap_or_default(),
    };
    notification::send_payment_receipt_typed(state, &receipt_event, "ADMIN_RESEND", Some(sent_by)).await;
    Ok(())
}

/// Sends the student's ID card on demand (admin "Send ID Card" action) —
/// requires a current ACTIVE/GRACE membership, since the ID number and card
/// layout are derived from it.
pub async fn send_id_card(state: &Arc<AppState>, user_id: Uuid, sent_by: &str) -> crate::error::Result<()> {
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("User not found".into()))?;
    let Some(mobile) = user.mobile.clone() else {
        return Err(AppError::BadRequest("Student has no mobile number on file".into()));
    };

    let membership = crate::services::membership::find_current_membership(state, user_id)
        .await?
        .ok_or_else(|| AppError::BadRequest("Student has no active or grace membership to issue an ID card for".into()))?;

    notification::send_student_id_card(
        state, user_id, membership.id, &user.name, Some(&mobile), user.email.as_deref(), Some(sent_by),
    )
    .await
    .map_err(AppError::BadRequest)
}

pub async fn broadcast(
    state: &Arc<AppState>,
    message: &str,
    sent_by: &str,
) -> crate::error::Result<BroadcastMessage> {
    // Matches Java's `findStudentsWithActiveMemberships` exactly: STUDENT role,
    // a mobile on file, and an EXISTS check (not a JOIN) so a student is
    // never targeted twice even if they somehow hold more than one ACTIVE
    // membership row. `end_date >= CURRENT_DATE` additionally excludes a
    // membership that's ACTIVE in name only because today's grace-transition
    // cron hasn't run yet.
    let users: Vec<(Uuid, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT u.id, u.mobile, u.email FROM users u
         WHERE u.role = 'STUDENT'
           AND u.mobile IS NOT NULL
           AND EXISTS (
               SELECT 1 FROM memberships m
               WHERE m.user_id = u.id AND m.status = 'ACTIVE' AND m.end_date >= CURRENT_DATE
           )
         ORDER BY u.name",
    )
    .fetch_all(&state.db)
    .await?;

    let recipient_count = users.iter().filter(|(_, m, _)| m.is_some()).count() as i32;

    let bcast = sqlx::query_as::<_, BroadcastMessage>(
        "INSERT INTO broadcast_messages (id, message, recipient_count, sent_at) VALUES (gen_random_uuid(), $1, $2, NOW()) RETURNING *",
    )
    .bind(message)
    .bind(recipient_count)
    .fetch_one(&state.db)
    .await?;

    let s = state.clone();
    let msg = message.to_string();
    let sent_by = sent_by.to_string();
    tokio::spawn(async move {
        notification::send_broadcast(&s, &users, &msg, &sent_by).await;
    });

    Ok(bcast)
}

pub async fn get_broadcast_history(
    state: &Arc<AppState>,
) -> crate::error::Result<Vec<BroadcastMessage>> {
    sqlx::query_as::<_, BroadcastMessage>(
        "SELECT * FROM broadcast_messages ORDER BY sent_at DESC LIMIT 5",
    )
    .fetch_all(&state.db)
    .await
    .map_err(AppError::Database)
}

pub async fn delete_broadcast(state: &Arc<AppState>, id: Uuid) -> crate::error::Result<()> {
    let result = sqlx::query("DELETE FROM broadcast_messages WHERE id = $1")
        .bind(id)
        .execute(&state.db)
        .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound("Broadcast message not found".into()));
    }
    Ok(())
}

// ── Cash membership ───────────────────────────────────────────────────────────

/// Admin-selectable payment mode for the three cash-desk write paths
/// (create_cash_membership, clear_dues, clear_pending_fees). Deliberately does
/// NOT accept "ONLINE-PG" — that value is only ever written by the real
/// gateway-verification code in services/membership.rs (verify_payment /
/// verify_and_pay_dues / verify_and_pay_pending), never by an admin action.
/// Missing/None defaults to CASH so older (not-yet-upgraded) clients that
/// don't send this field keep working unchanged. Centralized so the DB value
/// and the receipt label can't drift apart the way the old hardcoded 'CASH'
/// literal + hardcoded "CASH" receipt string did across all three call sites.
fn resolve_admin_payment_mode(raw: Option<&str>) -> crate::error::Result<(&'static str, &'static str)> {
    match raw.unwrap_or("CASH") {
        "CASH" => Ok(("CASH", "Cash")),
        "UPI-QR" => Ok(("UPI-QR", "UPI (QR)")),
        other => Err(AppError::BadRequest(format!(
            "Invalid payment mode '{other}' — must be CASH or UPI-QR"
        ))),
    }
}

pub async fn create_cash_membership(
    state: &Arc<AppState>,
    req: &CashMembershipRequest,
) -> crate::error::Result<serde_json::Value> {
    let plan = sqlx::query_as::<_, crate::models::membership::MembershipPlan>(
        "SELECT * FROM membership_plans WHERE id = $1",
    )
    .bind(req.plan_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| AppError::NotFound("Plan not found".into()))?;

    let (mode_db, mode_label) = resolve_admin_payment_mode(req.payment_mode.as_deref())?;

    let blocked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM memberships
         WHERE user_id = $1 AND (status = 'GRACE' OR (status = 'ACTIVE' AND end_date >= CURRENT_DATE)))",
    )
    .bind(req.user_id)
    .fetch_one(&state.db)
    .await?;
    if blocked {
        return Err(AppError::BadRequest(
            "This student already has an active membership or unresolved dues".into(),
        ));
    }

    // A previously released membership's GRACE dues are never cleared by
    // release_seat, and a separate partial-payment balance can linger on
    // `payments.pending_amount` independent of membership status. By default,
    // fold both into this new membership's total so the debt isn't silently
    // lost; `waive_old_dues` lets the admin write it off instead.
    let old_grace: Option<(Uuid, Decimal)> = sqlx::query_as(
        "SELECT id, dues_amount FROM memberships
         WHERE user_id = $1 AND status = 'EXPIRED' AND COALESCE(dues_amount, 0) > 0
         ORDER BY end_date DESC LIMIT 1",
    )
    .bind(req.user_id)
    .fetch_optional(&state.db)
    .await?;

    let old_pending_rows: Vec<(Uuid, Decimal)> = sqlx::query_as(
        "SELECT id, pending_amount FROM payments
         WHERE user_id = $1 AND status = 'SUCCESS' AND pending_amount > 0",
    )
    .bind(req.user_id)
    .fetch_all(&state.db)
    .await?;

    let old_dues_amount = old_grace.as_ref().map(|(_, d)| *d).unwrap_or_default();
    let old_pending_amount = old_pending_rows.iter().map(|(_, p)| *p).sum::<Decimal>();
    let old_total = old_dues_amount + old_pending_amount;
    let waive_old_dues = req.waive_old_dues.unwrap_or(false);
    let effective_price = if waive_old_dues { plan.price } else { plan.price + old_total };

    // Guards against a stale client value double-counting an amount as both
    // paid and owed (production incident this exact check was added for).
    let pending = req.pending_amount.unwrap_or_default();
    if req.amount + pending != effective_price {
        return Err(AppError::BadRequest(
            "Paid amount + pending amount must equal the plan price (plus any carried-over old dues)".into(),
        ));
    }

    let end_date = crate::services::membership::plan_end_date(req.start_date, plan.duration_days);

    // Validate the seat is real and actually free *before* creating the membership —
    // otherwise a conflict discovered later leaves a membership claiming a seat_number
    // it never actually reserved (services::seat::book_seat already does this check
    // correctly for the student self-serve flow; this mirrors it).
    let seat = if let Some(ref seat_num) = req.seat_number {
        let seat = sqlx::query_as::<_, crate::models::seat::Seat>(
            "SELECT * FROM seats WHERE seat_number = $1 AND is_active = true",
        )
        .bind(seat_num)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Seat {seat_num} not found")))?;

        let conflict: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM seat_bookings
             WHERE seat_id = $1
               AND status = 'ACTIVE'
               AND booking_date <= $3
               AND end_date >= $2
               AND (shift = $4 OR shift = 'FULL_DAY' OR $4::text = 'FULL_DAY')"#,
        )
        .bind(seat.id)
        .bind(req.start_date)
        .bind(end_date)
        .bind(&req.shift)
        .fetch_one(&state.db)
        .await?;

        if conflict > 0 {
            return Err(AppError::Conflict(format!(
                "Seat {seat_num} is already booked for {} during the requested period", req.shift
            )));
        }

        Some(seat)
    } else {
        None
    };

    let membership = sqlx::query_as::<_, Membership>(
        "INSERT INTO memberships (user_id, plan_id, seat_number, shift, start_date, end_date, status)
         VALUES ($1, $2, $3, $4, $5, $6, 'ACTIVE') RETURNING *",
    )
    .bind(req.user_id)
    .bind(req.plan_id)
    .bind(&req.seat_number)
    .bind(&req.shift)
    .bind(req.start_date)
    .bind(end_date)
    .fetch_one(&state.db)
    .await?;

    let invoice_id = crate::services::ids::generate_invoice_id();
    sqlx::query(
        "INSERT INTO payments (membership_id, user_id, amount, pending_amount, payment_gateway, invoice_id, status, period_start, period_end)
         VALUES ($1, $2, $3, $4, $5, $6, 'SUCCESS', $7, $8)",
    )
    .bind(membership.id)
    .bind(req.user_id)
    .bind(req.amount)
    .bind(req.pending_amount)
    .bind(mode_db)
    .bind(&invoice_id)
    .bind(req.start_date)
    .bind(end_date)
    .execute(&state.db)
    .await?;

    // Resolve the old debt now that the new membership/payment exists — this is
    // the same zero-it-out mechanism whether waived or carried over; the only
    // difference is whether `old_total` was folded into `effective_price` above
    // (and therefore actually collected in `req.amount`/`req.pending_amount`).
    if old_total > Decimal::ZERO {
        if let Some((old_membership_id, _)) = old_grace {
            sqlx::query("UPDATE memberships SET dues_amount = 0 WHERE id = $1")
                .bind(old_membership_id)
                .execute(&state.db)
                .await?;
        }
        for (payment_id, _) in &old_pending_rows {
            sqlx::query("UPDATE payments SET pending_amount = 0, updated_at = NOW() WHERE id = $1")
                .bind(payment_id)
                .execute(&state.db)
                .await?;
        }
    }

    // Assign seat — availability was already validated above, so this insert should
    // always succeed; the ON CONFLICT clause remains only as a defensive fallback for
    // reclaiming a slot released between the check above and this insert.
    if let Some(seat) = seat {
        sqlx::query("UPDATE memberships SET seat_id = $2 WHERE id = $1")
            .bind(membership.id)
            .bind(seat.id)
            .execute(&state.db)
            .await?;

        let rows_affected = sqlx::query(
            "INSERT INTO seat_bookings (seat_id, user_id, membership_id, shift, booking_date, end_date)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (seat_id, shift, booking_date) DO UPDATE SET
                 status = 'ACTIVE', user_id = EXCLUDED.user_id,
                 membership_id = EXCLUDED.membership_id, end_date = EXCLUDED.end_date
             WHERE seat_bookings.status != 'ACTIVE'",
        )
        .bind(seat.id)
        .bind(req.user_id)
        .bind(membership.id)
        .bind(&req.shift)
        .bind(req.start_date)
        .bind(end_date)
        .execute(&state.db)
        .await?
        .rows_affected();

        if rows_affected == 0 {
            return Err(AppError::Conflict(format!(
                "Seat {} was booked by someone else just now — please retry", req.seat_number.as_deref().unwrap_or_default()
            )));
        }
    }

    // Send booking confirmation notification to student and admin
    if let Ok(user) = sqlx::query_as::<_, crate::models::user::User>(
        "SELECT * FROM users WHERE id = $1",
    )
    .bind(req.user_id)
    .fetch_one(&state.db)
    .await
    {
        let info = notification::BookingInfo {
            user_id: req.user_id,
            membership_id: membership.id,
            user_name: user.name.clone(),
            user_mobile: user.mobile.clone(),
            user_email: user.email.clone(),
            plan_name: plan.name.clone(),
            plan_type: plan.plan_type.clone(),
            seat_number: req.seat_number.clone(),
            shift: req.shift.clone(),
            start_date: req.start_date,
            end_date,
            amount_paid: req.amount,
        };
        let s = state.clone();
        tokio::spawn(async move { notification::send_booking_confirmed(&s, &info).await });

        let s2 = state.clone();
        let receipt_event = notification::PaymentReceiptInfo {
            user_id: req.user_id,
            user_name: user.name.clone(),
            user_mobile: user.mobile.clone(),
            user_email: user.email.clone(),
            invoice_id: invoice_id.clone(),
            amount_paid: req.amount,
            amount_pending: pending,
            plan_name: plan.name.clone(),
            seat_number: req.seat_number.clone(),
            valid_upto: Some(end_date),
            payment_method: mode_label.into(),
        };
        tokio::spawn(async move { notification::send_payment_receipt(&s2, &receipt_event).await });
    }

    Ok(serde_json::json!({
        "membership_id": membership.id,
        "start_date": membership.start_date,
        "end_date": end_date,
        "status": "ACTIVE",
        "old_dues_amount": old_dues_amount,
        "old_pending_amount": old_pending_amount,
        "old_total": old_total,
        "waived_old_dues": waive_old_dues
    }))
}

// ── Seat change ───────────────────────────────────────────────────────────────

/// Reports whether extending `membership`'s own seat booking's `end_date` out
/// to `new_end` (which may be the far-future GRACE sentinel — a plain date
/// comparison in SQL, not the day-by-day cache-busting loop that sentinel is
/// dangerous with elsewhere) would newly overlap a *different* membership
/// already booked on the same physical seat. `membership_id != $2` excludes
/// the row being extended itself, since its own (pre-extension) range would
/// otherwise trivially "conflict" with the new one. Always `false` when the
/// membership never held a seat.
async fn seat_conflict_on_extension(
    state: &Arc<AppState>,
    membership: &Membership,
    new_end: NaiveDate,
) -> crate::error::Result<bool> {
    let Some(seat_id) = membership.seat_id else { return Ok(false) };
    let shift = membership.shift.as_deref().unwrap_or("FULL_DAY");

    let conflict: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM seat_bookings
         WHERE seat_id = $1
           AND status = 'ACTIVE'
           AND membership_id != $2
           AND booking_date <= $4
           AND end_date >= $3
           AND (shift = $5 OR shift = 'FULL_DAY' OR $5::text = 'FULL_DAY')"#,
    )
    .bind(seat_id)
    .bind(membership.id)
    .bind(membership.start_date)
    .bind(new_end)
    .bind(shift)
    .fetch_one(&state.db)
    .await?;

    Ok(conflict > 0)
}

/// `renew_seat`, `clear_dues`, `update_membership_plan`'s additional-days/
/// explicit-end-date branches, and `mark_membership_grace` all push a
/// booking's end_date further out in place (unlike
/// `change_membership_seat`/`book_seat`/`create_cash_membership`, which claim
/// a seat fresh and already conflict-check it) — this rejects the whole
/// action outright when that would double-book a seat a later tenant already
/// holds. Only suitable for a single interactive admin action with a caller
/// to report the error to; the batch job (`mark_expired_and_start_grace`)
/// uses `seat_conflict_on_extension` directly instead, since aborting an
/// entire nightly sweep over one problem membership isn't the right response
/// there (see that function for what it does instead).
async fn check_no_seat_conflict_on_extension(
    state: &Arc<AppState>,
    membership: &Membership,
    new_end: NaiveDate,
) -> crate::error::Result<()> {
    if seat_conflict_on_extension(state, membership, new_end).await? {
        return Err(AppError::Conflict(format!(
            "Seat {} is already booked by another student during the extended period",
            membership.seat_number.as_deref().unwrap_or("?")
        )));
    }
    Ok(())
}

pub async fn change_membership_seat(
    state: &Arc<AppState>,
    membership_id: Uuid,
    new_seat_number: &str,
) -> crate::error::Result<()> {
    let membership = sqlx::query_as::<_, Membership>(
        "SELECT * FROM memberships WHERE id = $1",
    )
    .bind(membership_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| AppError::NotFound("Membership not found".into()))?;

    if membership.status != "ACTIVE" {
        return Err(AppError::BadRequest(
            "Seat can only be changed for an ACTIVE membership".into(),
        ));
    }

    let new_seat = sqlx::query_as::<_, crate::models::seat::Seat>(
        "SELECT * FROM seats WHERE seat_number = $1 AND is_active = true",
    )
    .bind(new_seat_number)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| AppError::NotFound("Seat not found".into()))?;

    // Validate the new seat is actually free *before* releasing the old booking —
    // otherwise a conflict discovered later leaves the student with no seat at all
    // (old one released, new one silently not reserved because someone else holds it).
    let conflict: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM seat_bookings
         WHERE seat_id = $1
           AND status = 'ACTIVE'
           AND booking_date <= $3
           AND end_date >= $2
           AND (shift = $4 OR shift = 'FULL_DAY' OR $4::text = 'FULL_DAY')"#,
    )
    .bind(new_seat.id)
    .bind(membership.start_date)
    .bind(membership.end_date)
    .bind(membership.shift.as_deref().unwrap_or("FULL_DAY"))
    .fetch_one(&state.db)
    .await?;
    if conflict > 0 {
        return Err(AppError::Conflict(format!(
            "Seat {new_seat_number} is already booked during the requested period"
        )));
    }

    // Release old booking — end_date = LEAST(end_date, CURRENT_DATE) so the
    // old seat's history shows today (when the student actually left it),
    // not the membership's original future end_date, which is still ACTIVE
    // and legitimately in the future at this point (see release_seat, which
    // fixes the same class of stale-end_date bug for the GRACE sentinel).
    sqlx::query(
        "UPDATE seat_bookings SET status = 'RELEASED', end_date = LEAST(end_date, CURRENT_DATE)
         WHERE membership_id = $1 AND status = 'ACTIVE'",
    )
    .bind(membership_id)
    .execute(&state.db)
    .await?;

    // Create new booking, reclaiming any released slot for the same date
    let rows_affected = sqlx::query(
        "INSERT INTO seat_bookings (seat_id, user_id, membership_id, shift, booking_date, end_date)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (seat_id, shift, booking_date) DO UPDATE SET
             status = 'ACTIVE', user_id = EXCLUDED.user_id,
             membership_id = EXCLUDED.membership_id, end_date = EXCLUDED.end_date
         WHERE seat_bookings.status != 'ACTIVE'",
    )
    .bind(new_seat.id)
    .bind(membership.user_id)
    .bind(membership_id)
    .bind(&membership.shift)
    .bind(membership.start_date)
    .bind(membership.end_date)
    .execute(&state.db)
    .await?
    .rows_affected();

    if rows_affected == 0 {
        return Err(AppError::Conflict(format!(
            "Seat {new_seat_number} was booked by someone else just now — please retry"
        )));
    }

    sqlx::query(
        "UPDATE memberships SET seat_id = $2, seat_number = $3 WHERE id = $1",
    )
    .bind(membership_id)
    .bind(new_seat.id)
    .bind(new_seat_number)
    .execute(&state.db)
    .await?;

    if let Some(ref shift) = membership.shift {
        crate::services::seat::invalidate_seat_cache(
            state, shift, membership.start_date, membership.end_date,
        ).await;
    }

    Ok(())
}

/// Swaps the physical seat between two ACTIVE memberships — each student keeps
/// their own plan/shift/date range, only the seat_number/seat_id trade places.
/// Unlike `change_membership_seat`, no pre-flight conflict check against a third
/// party is needed: both seats are already legitimately held by exactly these
/// two memberships, so releasing both before reassigning (all in one transaction)
/// can't collide with anyone else's booking.
pub async fn swap_membership_seats(
    state: &Arc<AppState>,
    membership_id: Uuid,
    other_user_id: Uuid,
) -> crate::error::Result<()> {
    let membership_a = sqlx::query_as::<_, Membership>("SELECT * FROM memberships WHERE id = $1")
        .bind(membership_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Membership not found".into()))?;

    let membership_b = sqlx::query_as::<_, Membership>(
        "SELECT * FROM memberships WHERE user_id = $1 AND status = 'ACTIVE' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(other_user_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| AppError::BadRequest("The other student doesn't have an active membership".into()))?;

    if membership_a.id == membership_b.id {
        return Err(AppError::BadRequest("Cannot exchange a seat with the same student".into()));
    }
    if membership_a.status != "ACTIVE" {
        return Err(AppError::BadRequest("This student's membership must be ACTIVE to exchange seats".into()));
    }

    let (seat_id_a, seat_number_a) = match (membership_a.seat_id, membership_a.seat_number.clone()) {
        (Some(id), Some(num)) => (id, num),
        _ => return Err(AppError::BadRequest("This student doesn't currently have a seat".into())),
    };
    let (seat_id_b, seat_number_b) = match (membership_b.seat_id, membership_b.seat_number.clone()) {
        (Some(id), Some(num)) => (id, num),
        _ => return Err(AppError::BadRequest("The other student doesn't currently have a seat".into())),
    };

    let mut tx = state.db.begin().await.map_err(AppError::Database)?;

    // Release both current bookings first so the unique (seat_id, shift, booking_date)
    // constraint never has to reconcile two ACTIVE rows for the same seat at once.
    // end_date = LEAST(end_date, CURRENT_DATE): each old seat's history should
    // show today (when the swap happened), not the membership's own future
    // end_date — see change_membership_seat / release_seat for the same fix.
    sqlx::query("UPDATE seat_bookings SET status = 'RELEASED', end_date = LEAST(end_date, CURRENT_DATE) WHERE membership_id = $1 AND status = 'ACTIVE'")
        .bind(membership_a.id)
        .execute(&mut *tx)
        .await
        .map_err(AppError::Database)?;
    sqlx::query("UPDATE seat_bookings SET status = 'RELEASED', end_date = LEAST(end_date, CURRENT_DATE) WHERE membership_id = $1 AND status = 'ACTIVE'")
        .bind(membership_b.id)
        .execute(&mut *tx)
        .await
        .map_err(AppError::Database)?;

    // A takes B's old seat, keeping A's own shift/date range; reclaims the slot
    // just released above if the (seat, shift, date) key matches exactly.
    sqlx::query(
        "INSERT INTO seat_bookings (seat_id, user_id, membership_id, shift, booking_date, end_date)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (seat_id, shift, booking_date) DO UPDATE SET
             status = 'ACTIVE', user_id = EXCLUDED.user_id,
             membership_id = EXCLUDED.membership_id, end_date = EXCLUDED.end_date
         WHERE seat_bookings.status != 'ACTIVE'",
    )
    .bind(seat_id_b)
    .bind(membership_a.user_id)
    .bind(membership_a.id)
    .bind(&membership_a.shift)
    .bind(membership_a.start_date)
    .bind(membership_a.end_date)
    .execute(&mut *tx)
    .await
    .map_err(AppError::Database)?;

    // B takes A's old seat.
    sqlx::query(
        "INSERT INTO seat_bookings (seat_id, user_id, membership_id, shift, booking_date, end_date)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (seat_id, shift, booking_date) DO UPDATE SET
             status = 'ACTIVE', user_id = EXCLUDED.user_id,
             membership_id = EXCLUDED.membership_id, end_date = EXCLUDED.end_date
         WHERE seat_bookings.status != 'ACTIVE'",
    )
    .bind(seat_id_a)
    .bind(membership_b.user_id)
    .bind(membership_b.id)
    .bind(&membership_b.shift)
    .bind(membership_b.start_date)
    .bind(membership_b.end_date)
    .execute(&mut *tx)
    .await
    .map_err(AppError::Database)?;

    sqlx::query("UPDATE memberships SET seat_id = $2, seat_number = $3 WHERE id = $1")
        .bind(membership_a.id)
        .bind(seat_id_b)
        .bind(&seat_number_b)
        .execute(&mut *tx)
        .await
        .map_err(AppError::Database)?;
    sqlx::query("UPDATE memberships SET seat_id = $2, seat_number = $3 WHERE id = $1")
        .bind(membership_b.id)
        .bind(seat_id_a)
        .bind(&seat_number_a)
        .execute(&mut *tx)
        .await
        .map_err(AppError::Database)?;

    tx.commit().await.map_err(AppError::Database)?;

    if let Some(ref shift) = membership_a.shift {
        crate::services::seat::invalidate_seat_cache(state, shift, membership_a.start_date, membership_a.end_date).await;
    }
    if let Some(ref shift) = membership_b.shift {
        crate::services::seat::invalidate_seat_cache(state, shift, membership_b.start_date, membership_b.end_date).await;
    }

    Ok(())
}

pub async fn update_membership_plan(
    state: &Arc<AppState>,
    membership_id: Uuid,
    req: &UpdatePlanRequest,
) -> crate::error::Result<Membership> {
    let before = sqlx::query_as::<_, Membership>("SELECT * FROM memberships WHERE id = $1")
        .bind(membership_id)
        .fetch_one(&state.db)
        .await
        .map_err(AppError::Database)?;

    if let Some(new_plan_id) = req.plan_id {
        sqlx::query("UPDATE memberships SET plan_id = $2 WHERE id = $1")
            .bind(membership_id)
            .bind(new_plan_id)
            .execute(&state.db)
            .await?;
    }
    if let Some(extra_days) = req.additional_days {
        let new_end = before.end_date + chrono::Duration::days(extra_days as i64);
        check_no_seat_conflict_on_extension(state, &before, new_end).await?;

        sqlx::query(
            "UPDATE memberships SET end_date = end_date + ($2 || ' days')::INTERVAL WHERE id = $1",
        )
        .bind(membership_id)
        .bind(extra_days.to_string())
        .execute(&state.db)
        .await?;
        sqlx::query(
            "UPDATE seat_bookings SET end_date = end_date + ($2 || ' days')::INTERVAL
             WHERE membership_id = $1 AND status = 'ACTIVE'",
        )
        .bind(membership_id)
        .bind(extra_days.to_string())
        .execute(&state.db)
        .await?;
    }
    if let Some(end_date) = req.end_date {
        check_no_seat_conflict_on_extension(state, &before, end_date).await?;

        sqlx::query("UPDATE memberships SET end_date = $2 WHERE id = $1")
            .bind(membership_id)
            .bind(end_date)
            .execute(&state.db)
            .await?;
        sqlx::query(
            "UPDATE seat_bookings SET end_date = $2 WHERE membership_id = $1 AND status = 'ACTIVE'",
        )
        .bind(membership_id)
        .bind(end_date)
        .execute(&state.db)
        .await?;
    }

    let after = sqlx::query_as::<_, Membership>("SELECT * FROM memberships WHERE id = $1")
        .bind(membership_id)
        .fetch_one(&state.db)
        .await
        .map_err(AppError::Database)?;

    // Busting the cache is what keeps the seat map from showing stale
    // occupancy after an admin extends/shortens a booking here — same pattern
    // as change_membership_seat/clear_dues just above and below.
    // `memberships.end_date` is always a real, finite date — even while
    // GRACE (it's `seat_bookings.end_date` that carries the far-future
    // sentinel) — so no capping is needed here.
    if after.end_date != before.end_date {
        if let Some(ref shift) = after.shift {
            let from = before.end_date.min(after.end_date);
            let to = before.end_date.max(after.end_date);
            crate::services::seat::invalidate_seat_cache(state, shift, from, to).await;
        }
    }

    Ok(after)
}

// ── Change plan / shift (immediate) ──────────────────────────────────────────

/// Pro-rata outcome of switching plans on `effective_from` for an ACTIVE
/// membership ending `old_end`. The value of the remaining days at the old
/// plan's per-day rate (`price / duration_days`) is carried over:
/// - cheaper per-day rate → the end date moves out (whole days, rounded down);
/// - dearer per-day rate → end date unchanged, the shortfall (rounded to the
///   whole rupee) becomes a pending fee;
/// - same rate → nothing changes but the plan/shift.
///
/// Returns `(new_end, extra_days, extra_pending)`.
pub(crate) fn plan_change_maths(
    effective_from: NaiveDate,
    old_end: NaiveDate,
    old_price: Decimal,
    old_days: i32,
    new_price: Decimal,
    new_days: i32,
) -> (NaiveDate, i64, Decimal) {
    let remaining = ((old_end - effective_from).num_days() + 1).max(0);
    if remaining == 0 || old_days <= 0 || new_days <= 0 {
        return (old_end, 0, Decimal::ZERO);
    }
    let rem = Decimal::from(remaining);
    let old_cost = old_price * Decimal::from(new_days); // ∝ old per-day rate
    let new_cost = new_price * Decimal::from(old_days); // ∝ new per-day rate

    if new_cost < old_cost && new_price > Decimal::ZERO {
        // new_remaining = floor(remaining × old_rate / new_rate)
        let new_remaining = (rem * old_cost / new_cost).floor();
        let new_remaining: i64 = new_remaining.try_into().unwrap_or(remaining);
        let new_end = effective_from + chrono::Duration::days(new_remaining - 1);
        (new_end, (new_end - old_end).num_days(), Decimal::ZERO)
    } else if new_cost > old_cost {
        let old_rate = old_price / Decimal::from(old_days);
        let new_rate = new_price / Decimal::from(new_days);
        let extra = (rem * (new_rate - old_rate)).round_dp_with_strategy(0, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
        (old_end, 0, extra.max(Decimal::ZERO))
    } else {
        (old_end, 0, Decimal::ZERO)
    }
}

/// The resolved inputs of a plan change, shared by preview and apply.
struct PlanChangeCtx {
    membership: Membership,
    new_plan: MembershipPlan,
    preview: ChangePlanPreview,
    /// Start of the new booking row (today, or the membership start if later).
    effective_from: NaiveDate,
    /// End of the new booking row: the new end date, or the GRACE sentinel /
    /// whatever the held booking currently ends on.
    booking_end: NaiveDate,
    /// The membership's ACTIVE booking row, if it holds a seat.
    booking: Option<(Uuid, NaiveDate, NaiveDate)>, // (id, booking_date, end_date)
    /// Seat to move to when the current one isn't free (validated).
    target_seat: Option<crate::models::seat::Seat>,
}

/// Count ACTIVE bookings on `seat_id` that would clash with holding `shift`
/// over `[from, to]`, ignoring this membership's own bookings.
async fn seat_clashes<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    seat_id: Uuid,
    membership_id: Uuid,
    shift: &str,
    from: NaiveDate,
    to: NaiveDate,
) -> crate::error::Result<bool> {
    let n: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM seat_bookings
         WHERE seat_id = $1
           AND status = 'ACTIVE'
           AND membership_id != $2
           AND booking_date <= $4
           AND end_date >= $3
           AND (shift = $5 OR shift = 'FULL_DAY' OR $5::text = 'FULL_DAY')"#,
    )
    .bind(seat_id)
    .bind(membership_id)
    .bind(from)
    .bind(to)
    .bind(shift)
    .fetch_one(exec)
    .await?;
    Ok(n > 0)
}

async fn build_plan_change(
    state: &Arc<AppState>,
    membership_id: Uuid,
    req: &ChangePlanRequest,
) -> crate::error::Result<PlanChangeCtx> {
    let membership = sqlx::query_as::<_, Membership>("SELECT * FROM memberships WHERE id = $1")
        .bind(membership_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Membership not found".into()))?;

    if membership.status != "ACTIVE" && membership.status != "GRACE" {
        return Err(AppError::BadRequest(
            "Plan can only be changed for an ACTIVE or GRACE membership".into(),
        ));
    }

    let queued: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM memberships WHERE user_id = $1 AND status = 'QUEUED'",
    )
    .bind(membership.user_id)
    .fetch_one(&state.db)
    .await?;
    if queued > 0 {
        return Err(AppError::Conflict(
            "Student already has a queued renewal (booked on the current plan/shift) — cancel or let it start before changing the plan".into(),
        ));
    }

    let old_plan = sqlx::query_as::<_, MembershipPlan>("SELECT * FROM membership_plans WHERE id = $1")
        .bind(membership.plan_id)
        .fetch_one(&state.db)
        .await?;
    let new_plan = sqlx::query_as::<_, MembershipPlan>(
        "SELECT * FROM membership_plans WHERE id = $1 AND is_active = true",
    )
    .bind(req.plan_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| AppError::NotFound("Plan not found or inactive".into()))?;

    let new_shift = if new_plan.plan_type == "FULL_DAY" {
        "FULL_DAY".to_string()
    } else {
        match req.shift.as_deref() {
            Some(s @ ("MORNING" | "EVENING")) => s.to_string(),
            _ => return Err(AppError::BadRequest("Choose MORNING or EVENING for a half-day plan".into())),
        }
    };

    let old_shift = membership.shift.clone();
    if new_plan.id == membership.plan_id && old_shift.as_deref() == Some(new_shift.as_str()) {
        return Err(AppError::BadRequest("Student is already on this plan and shift".into()));
    }

    let today = chrono::Local::now().date_naive();
    let effective_from = today.max(membership.start_date);
    let is_grace = membership.status == "GRACE";

    let (new_end, extra_days, extra_pending, old_dues, new_dues) = if is_grace {
        // Every term missed so far, re-billed at the new plan's price/term.
        let terms = crate::services::membership::grace_terms_due(membership.end_date, new_plan.duration_days, today);
        (membership.end_date, 0, Decimal::ZERO, membership.dues_amount, Some(new_plan.price * Decimal::from(terms)))
    } else {
        let (e, d, p) = plan_change_maths(
            effective_from, membership.end_date,
            old_plan.price, old_plan.duration_days, new_plan.price, new_plan.duration_days,
        );
        (e, d, p, None, None)
    };

    let booking: Option<(Uuid, NaiveDate, NaiveDate)> = sqlx::query_as(
        "SELECT id, booking_date, end_date FROM seat_bookings
         WHERE membership_id = $1 AND status = 'ACTIVE'
         ORDER BY booking_date DESC LIMIT 1",
    )
    .bind(membership.id)
    .fetch_optional(&state.db)
    .await?;
    // A held booking that already ended (GRACE without a sentinel hold) holds
    // nothing from today on, so there's no seat to re-shift.
    let booking = booking.filter(|(_, _, end)| *end >= effective_from);

    let booking_end = match (is_grace, booking) {
        (true, Some((_, _, end))) => end, // keep the GRACE hold (usually the sentinel)
        _ => new_end,
    };

    let (current_seat_free, free_seats) = match (membership.seat_id, booking) {
        (Some(seat_id), Some(_)) => {
            let clash = seat_clashes(&state.db, seat_id, membership.id, &new_shift, effective_from, booking_end).await?;
            let free = if clash {
                sqlx::query_scalar::<_, String>(
                    r#"SELECT s.seat_number FROM seats s
                     WHERE s.is_active = true
                       AND NOT EXISTS (
                         SELECT 1 FROM seat_bookings sb
                          WHERE sb.seat_id = s.id
                            AND sb.status = 'ACTIVE'
                            AND sb.membership_id != $1
                            AND sb.booking_date <= $3
                            AND sb.end_date >= $2
                            AND (sb.shift = $4 OR sb.shift = 'FULL_DAY' OR $4::text = 'FULL_DAY'))
                     ORDER BY s.row_label, s.seat_index"#,
                )
                .bind(membership.id)
                .bind(effective_from)
                .bind(booking_end)
                .bind(&new_shift)
                .fetch_all(&state.db)
                .await?
            } else {
                Vec::new()
            };
            (!clash, free)
        }
        _ => (true, Vec::new()),
    };

    let mut target_seat = None;
    let has_seat = membership.seat_id.is_some() && booking.is_some();
    if has_seat && !current_seat_free {
        if let Some(sn) = req.seat_number.as_deref().filter(|s| !s.trim().is_empty()) {
            let seat = sqlx::query_as::<_, crate::models::seat::Seat>(
                "SELECT * FROM seats WHERE seat_number = $1 AND is_active = true",
            )
            .bind(sn)
            .fetch_optional(&state.db)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("Seat {sn} not found")))?;
            if seat_clashes(&state.db, seat.id, membership.id, &new_shift, effective_from, booking_end).await? {
                return Err(AppError::Conflict(format!(
                    "Seat {sn} is already booked for this shift during the period"
                )));
            }
            target_seat = Some(seat);
        }
    }

    let new_seat = match &target_seat {
        Some(s) => Some(s.seat_number.clone()),
        None if current_seat_free => membership.seat_number.clone(),
        None => None,
    };

    let preview = ChangePlanPreview {
        membership_id: membership.id,
        status: membership.status.clone(),
        old_plan_id: old_plan.id,
        old_plan_name: old_plan.name.clone(),
        new_plan_id: new_plan.id,
        new_plan_name: new_plan.name.clone(),
        old_shift,
        new_shift,
        current_seat: membership.seat_number.clone(),
        current_seat_free,
        new_seat,
        old_end_date: membership.end_date,
        new_end_date: new_end,
        extra_days,
        extra_pending,
        old_dues,
        new_dues,
        free_seats,
    };

    Ok(PlanChangeCtx { membership, new_plan, preview, effective_from, booking_end, booking, target_seat })
}

pub async fn preview_plan_change(
    state: &Arc<AppState>,
    membership_id: Uuid,
    req: &ChangePlanRequest,
) -> crate::error::Result<ChangePlanPreview> {
    Ok(build_plan_change(state, membership_id, req).await?.preview)
}

/// Switches an ACTIVE/GRACE membership to another plan and/or shift,
/// effective today. Seat booking is split (old row released yesterday, new
/// row from today) so the seat history and map stay accurate; see
/// `plan_change_maths` for how the remaining value is carried over. GRACE
/// dues are reset to the new plan's price. Notifies the student and re-sends
/// the ID card afterwards (best-effort).
pub async fn change_membership_plan(
    state: &Arc<AppState>,
    membership_id: Uuid,
    req: &ChangePlanRequest,
    admin_name: &str,
) -> crate::error::Result<ChangePlanPreview> {
    let ctx = build_plan_change(state, membership_id, req).await?;
    let PlanChangeCtx { membership, new_plan, preview, effective_from, booking_end, booking, target_seat } = ctx;

    let has_seat = membership.seat_id.is_some() && booking.is_some();
    if has_seat && !preview.current_seat_free && target_seat.is_none() {
        return Err(AppError::Conflict(format!(
            "Seat {} is taken for the {} shift — pick another seat",
            membership.seat_number.as_deref().unwrap_or("?"),
            preview.new_shift
        )));
    }

    let mut tx = state.db.begin().await.map_err(AppError::Database)?;

    // Re-read under lock so a concurrent admin action can't interleave.
    let locked = sqlx::query_as::<_, Membership>("SELECT * FROM memberships WHERE id = $1 FOR UPDATE")
        .bind(membership_id)
        .fetch_one(&mut *tx)
        .await?;
    if locked.status != membership.status
        || locked.plan_id != membership.plan_id
        || locked.shift != membership.shift
        || locked.end_date != membership.end_date
        || locked.seat_id != membership.seat_id
    {
        return Err(AppError::Conflict("Membership changed meanwhile — please refresh and retry".into()));
    }

    let (seat_id, seat_number) = match &target_seat {
        Some(s) => (Some(s.id), Some(s.seat_number.clone())),
        None => (membership.seat_id, membership.seat_number.clone()),
    };

    if let (Some(sid), Some((booking_id, booking_date, _))) = (seat_id, booking) {
        // Re-check inside the transaction.
        if seat_clashes(&mut *tx, sid, membership.id, &preview.new_shift, effective_from, booking_end).await? {
            return Err(AppError::Conflict(format!(
                "Seat {} was just booked by someone else for this shift — please retry",
                seat_number.as_deref().unwrap_or("?")
            )));
        }

        if booking_date >= effective_from {
            // Booking hasn't started yet (or starts today): rewrite in place.
            sqlx::query("UPDATE seat_bookings SET seat_id = $2, shift = $3, end_date = $4 WHERE id = $1")
                .bind(booking_id)
                .bind(sid)
                .bind(&preview.new_shift)
                .bind(booking_end)
                .execute(&mut *tx)
                .await?;
        } else {
            // Old row ends yesterday so the freed half is bookable from today.
            sqlx::query(
                "UPDATE seat_bookings SET status = 'RELEASED', end_date = $2 WHERE id = $1",
            )
            .bind(booking_id)
            .bind(effective_from - chrono::Duration::days(1))
            .execute(&mut *tx)
            .await?;

            let rows = sqlx::query(
                "INSERT INTO seat_bookings (seat_id, user_id, membership_id, shift, booking_date, end_date)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (seat_id, shift, booking_date) DO UPDATE SET
                     status = 'ACTIVE', user_id = EXCLUDED.user_id,
                     membership_id = EXCLUDED.membership_id, end_date = EXCLUDED.end_date
                 WHERE seat_bookings.status != 'ACTIVE'",
            )
            .bind(sid)
            .bind(membership.user_id)
            .bind(membership.id)
            .bind(&preview.new_shift)
            .bind(effective_from)
            .bind(booking_end)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if rows == 0 {
                return Err(AppError::Conflict(format!(
                    "Seat {} was just booked by someone else for this shift — please retry",
                    seat_number.as_deref().unwrap_or("?")
                )));
            }
        }
    }

    sqlx::query(
        "UPDATE memberships
            SET plan_id = $2, shift = $3, seat_id = $4, seat_number = $5, end_date = $6,
                dues_amount = COALESCE($7, dues_amount),
                dues_terms = COALESCE($8, dues_terms)
          WHERE id = $1",
    )
    .bind(membership.id)
    .bind(new_plan.id)
    .bind(&preview.new_shift)
    .bind(seat_id)
    .bind(&seat_number)
    .bind(preview.new_end_date)
    .bind(preview.new_dues)
    .bind(preview.new_dues.map(|_| {
        crate::services::membership::grace_terms_due(
            preview.old_end_date, new_plan.duration_days, chrono::Local::now().date_naive(),
        )
    }))
    .execute(&mut *tx)
    .await?;

    if preview.extra_pending > Decimal::ZERO {
        sqlx::query(
            "INSERT INTO payments (membership_id, user_id, amount, pending_amount, payment_gateway, invoice_id, status, period_start, period_end)
             VALUES ($1, $2, 0, $3, 'ADJUSTMENT', $4, 'SUCCESS', $5, $6)",
        )
        .bind(membership.id)
        .bind(membership.user_id)
        .bind(preview.extra_pending)
        .bind(ids::generate_invoice_id())
        .bind(effective_from)
        .bind(preview.new_end_date)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await.map_err(AppError::Database)?;

    // Cache: both shifts, from today to the later real end date — never the
    // GRACE sentinel (invalidate_seat_cache loops day by day).
    let to = membership.end_date.max(preview.new_end_date).max(effective_from);
    let mut shifts: Vec<&str> = vec![preview.new_shift.as_str()];
    if let Some(s) = membership.shift.as_deref() { shifts.push(s); }
    if shifts.iter().any(|s| *s != "FULL_DAY") { shifts.push("FULL_DAY"); }
    shifts.sort_unstable();
    shifts.dedup();
    for s in shifts {
        crate::services::seat::invalidate_seat_cache(state, s, effective_from, to).await;
    }

    notify_plan_changed(state, membership.user_id, &preview, admin_name).await;

    Ok(ChangePlanPreview { new_seat: seat_number, ..preview })
}

fn shift_label(shift: &str) -> &'static str {
    match shift {
        "MORNING" => "Morning",
        "EVENING" => "Evening",
        _ => "Full Day",
    }
}

async fn notify_plan_changed(state: &Arc<AppState>, user_id: Uuid, p: &ChangePlanPreview, admin_name: &str) {
    let Ok(user) = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(&state.db)
        .await
    else {
        return;
    };

    let setting = settings::setting_for(state, "PLAN_CHANGED").await;
    let seat = p.new_seat.as_deref().unwrap_or("\u{2014}");
    if setting.send_to_student {
        let mut msg = format!(
            "\u{1F504} Plan Changed\n\nHi {},\n\nYour library plan has been changed.\n\nPlan  : {}\nShift : {}\nSeat  : {seat}\n",
            user.name, p.new_plan_name, shift_label(&p.new_shift),
        );
        if p.status == "GRACE" {
            if let Some(d) = p.new_dues { msg.push_str(&format!("Dues  : Rs.{d:.0}\n")); }
        } else {
            msg.push_str(&format!("Valid till: {}\n", p.new_end_date.format("%d %b %Y")));
            if p.extra_days > 0 {
                msg.push_str(&format!("\nYour remaining balance was carried over: +{} days.\n", p.extra_days));
            }
            if p.extra_pending > Decimal::ZERO {
                msg.push_str(&format!("\nRs.{:.0} has been added to your pending fees for the upgrade.\n", p.extra_pending));
            }
        }
        msg.push_str("\n\u{1F4DA} Target Zone Library Team");
        let msg = settings::apply_hindi(&msg, &setting, true);
        notification::send_direct_message(
            state, &LogMeta::manual(user_id, nlog::PLAN_CHANGED, admin_name),
            user.mobile.as_deref(), user.email.as_deref(), &msg,
        ).await;
    }
    if setting.send_to_admin {
        let admin_msg = format!(
            "Plan Changed\nStudent: {}\n{} ({}) \u{2192} {} ({})\nSeat: {seat}\nValid till: {}{}",
            user.name,
            p.old_plan_name, p.old_shift.as_deref().map(shift_label).unwrap_or("\u{2014}"),
            p.new_plan_name, shift_label(&p.new_shift),
            p.new_end_date.format("%d %b %Y"),
            if p.extra_pending > Decimal::ZERO { format!("\nPending added: Rs.{:.0}", p.extra_pending) } else { String::new() },
        );
        if !state.config.admin_whatsapp.is_empty() {
            notification::send_whatsapp_to(state, &state.config.admin_whatsapp.clone(), &admin_msg).await;
        }
        notification::send_email_to(state, &state.config.admin_email.clone(), "Message from Target Zone", &admin_msg).await;
    }

    // The ID card shows the plan name, so re-issue it.
    if let Err(e) = send_id_card(state, user_id, admin_name).await {
        tracing::warn!("plan change: ID card re-send failed for {user_id}: {e:?}");
    }
}

#[cfg(test)]
mod plan_change_tests {
    use super::plan_change_maths;
    use chrono::NaiveDate;
    use rust_decimal::Decimal;

    fn d(s: &str) -> NaiveDate { s.parse().unwrap() }
    fn dec(n: i64) -> Decimal { Decimal::from(n) }

    #[test]
    fn downgrade_extends_end_date() {
        // 15 days left on ₹1800/30 Full; Half ₹1200/30 → 15 × 60 / 40 = 22.5 → 22 days.
        let (end, extra, pend) = plan_change_maths(d("2026-11-16"), d("2026-11-30"), dec(1800), 30, dec(1200), 30);
        assert_eq!(end, d("2026-12-07"));
        assert_eq!(extra, 7);
        assert_eq!(pend, Decimal::ZERO);
    }

    #[test]
    fn upgrade_adds_pending() {
        // 15 days × (60 − 40) = ₹300, end date unchanged.
        let (end, extra, pend) = plan_change_maths(d("2026-11-16"), d("2026-11-30"), dec(1200), 30, dec(1800), 30);
        assert_eq!(end, d("2026-11-30"));
        assert_eq!(extra, 0);
        assert_eq!(pend, dec(300));
    }

    #[test]
    fn same_rate_changes_nothing() {
        let (end, extra, pend) = plan_change_maths(d("2026-11-16"), d("2026-11-30"), dec(1200), 30, dec(1200), 30);
        assert_eq!((end, extra, pend), (d("2026-11-30"), 0, Decimal::ZERO));
    }

    #[test]
    fn rounds_pending_to_whole_rupee() {
        // 7 days × (1800/30 − 1100/30) = 7 × 23.33 = 163.33 → 163
        let (_, _, pend) = plan_change_maths(d("2026-11-24"), d("2026-11-30"), dec(1100), 30, dec(1800), 30);
        assert_eq!(pend, dec(163));
    }

    #[test]
    fn expired_or_last_day() {
        // Already past end: nothing to carry.
        let r = plan_change_maths(d("2026-12-05"), d("2026-11-30"), dec(1800), 30, dec(1200), 30);
        assert_eq!(r, (d("2026-11-30"), 0, Decimal::ZERO));
        // Last day: 1 × 60/40 = 1.5 → 1 day, no extension.
        let r = plan_change_maths(d("2026-11-30"), d("2026-11-30"), dec(1800), 30, dec(1200), 30);
        assert_eq!(r, (d("2026-11-30"), 0, Decimal::ZERO));
    }

    #[test]
    fn different_durations_use_per_day_rate() {
        // Full 90 days ₹4800 (53.33/day) → Half 30 ₹1200 (40/day), 30 days left:
        // 30 × 53.33 / 40 = 40 days.
        let (end, extra, _) = plan_change_maths(d("2026-11-01"), d("2026-11-30"), dec(4800), 90, dec(1200), 30);
        assert_eq!(extra, 10);
        assert_eq!(end, d("2026-12-10"));
    }
}

// ── Grace / dues admin actions ───────────────────────────────────────────────

/// Force-frees a seat from an ACTIVE (currently-paying) or GRACE membership —
/// dues, if any, are NOT waived. `notify_student` is a per-call choice, not a
/// persistent setting.
pub async fn release_seat(
    state: &Arc<AppState>,
    membership_id: Uuid,
    notify_student: bool,
) -> crate::error::Result<()> {
    let membership = sqlx::query_as::<_, Membership>(
        "SELECT * FROM memberships WHERE id = $1 AND status IN ('ACTIVE', 'GRACE')",
    )
    .bind(membership_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| AppError::NotFound("No active or grace membership found".into()))?;

    sqlx::query("UPDATE memberships SET status = 'EXPIRED' WHERE id = $1")
        .bind(membership_id)
        .execute(&state.db)
        .await?;

    // LEAST(...) clamps end_date to today: a GRACE membership's booking sits
    // at the 9999-12-31 hold-indefinitely sentinel (see mark_expired_and_
    // start_grace / mark_membership_grace) and this is the standard way an
    // admin resolves that hold, so leaving it unclamped would make this
    // seat's most recent history entry permanently show a bogus far-future
    // end date once nothing later comes along to clamp it in get_seat_history.
    // Also correctly clamps a still-in-range ACTIVE booking released early.
    let bookings = sqlx::query_as::<_, crate::models::seat::SeatBooking>(
        "UPDATE seat_bookings
         SET status = 'RELEASED', end_date = LEAST(end_date, CURRENT_DATE)
         WHERE membership_id = $1 AND status = 'ACTIVE'
         RETURNING *",
    )
    .bind(membership_id)
    .fetch_all(&state.db)
    .await?;

    let user_name = sqlx::query_scalar::<_, String>("SELECT name FROM users WHERE id = $1")
        .bind(membership.user_id)
        .fetch_optional(&state.db)
        .await?
        .unwrap_or_else(|| "Unknown".to_string());

    for b in &bookings {
        // A released seat becomes bookable again for upcoming dates, so the
        // invalidation must look forward, not just at/before today — matches
        // Java's `releaseSeat` (`today` .. `today + 14 days`). A GRACE
        // booking's end_date may be the far-future sentinel, which would hang
        // the day-by-day cache-busting loop if ever used as the upper bound,
        // so the window here is hardcoded rather than derived from it.
        let today = chrono::Local::now().date_naive();
        let from = b.booking_date.min(today);
        let to = today + chrono::Duration::days(14);
        crate::services::seat::invalidate_seat_cache(state, &b.shift, from, to).await;

        let s = state.clone();
        let uname = user_name.clone();
        let seat_num = sqlx::query_scalar::<_, String>("SELECT seat_number FROM seats WHERE id = $1")
            .bind(b.seat_id)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| "N/A".to_string());
        tokio::spawn(async move { notification::send_seat_expired(&s, &uname, &seat_num).await });
    }

    if notify_student {
        let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1")
            .bind(membership.user_id)
            .fetch_optional(&state.db)
            .await?;
        if let Some(user) = user {
            let msg = "Your library seat has been released due to non-payment. Please contact the library or clear your dues to book again. - Target Zone Library Team".to_string();
            notification::send_direct_message(
                state, &LogMeta::auto(user.id, nlog::SEAT_RELEASED),
                user.mobile.as_deref(), user.email.as_deref(), &msg,
            ).await;
        }
    }

    Ok(())
}

/// Admin manual +1 month extension for an already-PAID ACTIVE student.
pub async fn renew_seat(state: &Arc<AppState>, membership_id: Uuid) -> crate::error::Result<Membership> {
    let membership = sqlx::query_as::<_, Membership>(
        "SELECT * FROM memberships WHERE id = $1 AND status = 'ACTIVE'",
    )
    .bind(membership_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| AppError::NotFound("No active membership found".into()))?;

    let new_end = crate::services::membership::calendar_months_end(membership.end_date + chrono::Duration::days(1), 1);

    check_no_seat_conflict_on_extension(state, &membership, new_end).await?;

    let updated = sqlx::query_as::<_, Membership>(
        "UPDATE memberships SET end_date = $2 WHERE id = $1 RETURNING *",
    )
    .bind(membership_id)
    .bind(new_end)
    .fetch_one(&state.db)
    .await?;

    sqlx::query("UPDATE seat_bookings SET end_date = $2 WHERE membership_id = $1 AND status = 'ACTIVE'")
        .bind(membership_id)
        .bind(new_end)
        .execute(&state.db)
        .await?;

    if let Some(ref shift) = updated.shift {
        crate::services::seat::invalidate_seat_cache(state, shift, membership.end_date, new_end).await;
    }

    Ok(updated)
}

/// Admin correction: a membership was wrongly marked fully paid — void the
/// erroneous latest Payment row and record the real (partial) amount owed.
pub async fn mark_membership_pending(
    state: &Arc<AppState>,
    membership_id: Uuid,
    pending_amount: Decimal,
) -> crate::error::Result<()> {
    let membership = sqlx::query_as::<_, Membership>("SELECT * FROM memberships WHERE id = $1")
        .bind(membership_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Membership not found".into()))?;

    if membership.status != "ACTIVE" {
        return Err(AppError::BadRequest(
            "Only an ACTIVE membership can be marked Pending".into(),
        ));
    }

    let plan = sqlx::query_as::<_, MembershipPlan>("SELECT * FROM membership_plans WHERE id = $1")
        .bind(membership.plan_id)
        .fetch_one(&state.db)
        .await?;

    if pending_amount > plan.price {
        return Err(AppError::BadRequest(format!(
            "Pending amount (₹{pending_amount}) cannot exceed the plan price (₹{})",
            plan.price
        )));
    }

    // The replacement row keeps the voided row's period.
    let latest: Option<(String, Option<NaiveDate>, Option<NaiveDate>)> = sqlx::query_as(
        "DELETE FROM payments WHERE id = (
            SELECT id FROM payments WHERE membership_id = $1 AND payment_gateway IS DISTINCT FROM 'ADJUSTMENT' ORDER BY created_at DESC LIMIT 1
         ) RETURNING payment_gateway, period_start, period_end",
    )
    .bind(membership_id)
    .fetch_optional(&state.db)
    .await?;
    let (latest_gateway, period_start, period_end) = match latest {
        Some((g, ps, pe)) => (Some(g), ps, pe),
        None => (None, None, None),
    };

    let paid_amount = (plan.price - pending_amount).max(Decimal::ZERO);

    sqlx::query(
        "INSERT INTO payments (membership_id, user_id, amount, pending_amount, payment_gateway, invoice_id, status, period_start, period_end)
         VALUES ($1, $2, $3, $4, $5, $6, 'SUCCESS', $7, $8)",
    )
    .bind(membership_id)
    .bind(membership.user_id)
    .bind(paid_amount)
    .bind(pending_amount)
    .bind(latest_gateway.unwrap_or_else(|| "CASH".to_string()))
    .bind(ids::generate_invoice_id())
    .bind(period_start)
    .bind(period_end)
    .execute(&state.db)
    .await?;

    Ok(())
}

/// Admin correction: a membership was wrongly marked fully paid — it's
/// actually unresolved dues. Resets `end_date` to today (else "days
/// overdue" would go negative), sets `dues_amount = plan.price`, and pushes
/// the linked seat booking to the far-future sentinel like the grace cron does.
pub async fn mark_membership_grace(state: &Arc<AppState>, membership_id: Uuid) -> crate::error::Result<()> {
    let membership = sqlx::query_as::<_, Membership>("SELECT * FROM memberships WHERE id = $1")
        .bind(membership_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Membership not found".into()))?;

    if membership.status != "ACTIVE" {
        return Err(AppError::BadRequest(
            "Only an ACTIVE membership can be marked Grace".into(),
        ));
    }

    // GRACE holds the seat indefinitely (the far-future sentinel below), so
    // this must reject up front if a different membership already holds a
    // legitimate future booking on the same seat — otherwise this would
    // silently double-book it. A single interactive admin action, so
    // rejecting outright (rather than the batch job's skip-and-continue) is
    // the right response; see `check_no_seat_conflict_on_extension`.
    let far_future = NaiveDate::from_ymd_opt(9999, 12, 31).expect("valid sentinel date");
    check_no_seat_conflict_on_extension(state, &membership, far_future).await?;

    let plan = sqlx::query_as::<_, MembershipPlan>("SELECT * FROM membership_plans WHERE id = $1")
        .bind(membership.plan_id)
        .fetch_one(&state.db)
        .await?;

    // The replacement row keeps the voided row's period.
    let latest: Option<(String, Option<NaiveDate>, Option<NaiveDate>)> = sqlx::query_as(
        "DELETE FROM payments WHERE id = (
            SELECT id FROM payments WHERE membership_id = $1 AND payment_gateway IS DISTINCT FROM 'ADJUSTMENT' ORDER BY created_at DESC LIMIT 1
         ) RETURNING payment_gateway, period_start, period_end",
    )
    .bind(membership_id)
    .fetch_optional(&state.db)
    .await?;
    let (latest_gateway, period_start, period_end) = match latest {
        Some((g, ps, pe)) => (Some(g), ps, pe),
        None => (None, None, None),
    };

    // Void the incorrect payment with a zero-amount corrected row — the real
    // amount owed lives in memberships.dues_amount, not payments.pending_amount.
    sqlx::query(
        "INSERT INTO payments (membership_id, user_id, amount, pending_amount, payment_gateway, invoice_id, status, period_start, period_end)
         VALUES ($1, $2, 0, 0, $3, $4, 'SUCCESS', $5, $6)",
    )
    .bind(membership_id)
    .bind(membership.user_id)
    .bind(latest_gateway.unwrap_or_else(|| "CASH".to_string()))
    .bind(ids::generate_invoice_id())
    .bind(period_start)
    .bind(period_end)
    .execute(&state.db)
    .await?;

    let today = chrono::Local::now().date_naive();

    sqlx::query(
        "UPDATE memberships SET status = 'GRACE', end_date = $2, dues_amount = $3, dues_terms = 1 WHERE id = $1",
    )
    .bind(membership_id)
    .bind(today)
    .bind(plan.price)
    .execute(&state.db)
    .await?;

    sqlx::query(
        "UPDATE seat_bookings SET end_date = $2 WHERE membership_id = $1 AND status = 'ACTIVE'",
    )
    .bind(membership_id)
    .bind(far_future)
    .execute(&state.db)
    .await?;

    if let Some(ref shift) = membership.shift {
        // Bounded (never the far-future sentinel as an upper bound) but wide
        // enough forward to actually cover the held-indefinitely seat map —
        // matches Java's markMembershipGrace (`today` .. `today + 60 days`).
        crate::services::seat::invalidate_seat_cache(state, shift, today, today + chrono::Duration::days(60)).await;
    }

    Ok(())
}

/// Admin dues clearance — full or partial. Extends `end_date` from the
/// membership's existing (stale) end_date, not from today, by one plan term
/// per term the dues billed for (`dues_terms`, accrued by the nightly sweep),
/// so the student ends up paid through the current term.
pub async fn clear_dues(
    state: &Arc<AppState>,
    membership_id: Uuid,
    amount_cleared: Decimal,
    payment_mode: Option<&str>,
) -> crate::error::Result<()> {
    let membership = sqlx::query_as::<_, Membership>(
        "SELECT * FROM memberships WHERE id = $1 AND status = 'GRACE'",
    )
    .bind(membership_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| AppError::NotFound("No grace membership found".into()))?;

    let dues = membership.dues_amount.unwrap_or_default();
    if amount_cleared <= Decimal::ZERO || amount_cleared > dues {
        return Err(AppError::BadRequest("Amount cleared must be between 0 and the outstanding dues".into()));
    }

    let (mode_db, mode_label) = resolve_admin_payment_mode(payment_mode)?;

    let remainder = dues - amount_cleared;
    let plan = sqlx::query_as::<_, MembershipPlan>("SELECT * FROM membership_plans WHERE id = $1")
        .bind(membership.plan_id)
        .fetch_one(&state.db)
        .await?;
    // Covers every term the accrued dues billed for (one plan term each), so
    // a student overdue by months doesn't land back in GRACE on the next sweep.
    let dues_terms: i32 = sqlx::query_scalar("SELECT dues_terms FROM memberships WHERE id = $1")
        .bind(membership_id)
        .fetch_one(&state.db)
        .await?;
    let new_end = crate::services::membership::plan_terms_end(
        membership.end_date + chrono::Duration::days(1), plan.duration_days, dues_terms,
    );

    check_no_seat_conflict_on_extension(state, &membership, new_end).await?;

    let invoice_id = ids::generate_invoice_id();
    sqlx::query(
        "INSERT INTO payments (membership_id, user_id, amount, pending_amount, payment_gateway, invoice_id, status, period_start, period_end)
         VALUES ($1, $2, $3, $4, $5, $6, 'SUCCESS', $7, $8)",
    )
    .bind(membership_id)
    .bind(membership.user_id)
    .bind(amount_cleared)
    .bind(remainder)
    .bind(mode_db)
    .bind(&invoice_id)
    .bind(membership.end_date + chrono::Duration::days(1))
    .bind(new_end)
    .execute(&state.db)
    .await?;

    let updated = sqlx::query_as::<_, Membership>(
        "UPDATE memberships SET status = 'ACTIVE', dues_amount = 0, dues_terms = 0, end_date = $2 WHERE id = $1 RETURNING *",
    )
    .bind(membership_id)
    .bind(new_end)
    .fetch_one(&state.db)
    .await?;

    sqlx::query("UPDATE seat_bookings SET end_date = $2 WHERE membership_id = $1 AND status = 'ACTIVE'")
        .bind(membership_id)
        .bind(new_end)
        .execute(&state.db)
        .await?;

    if let Some(ref shift) = updated.shift {
        crate::services::seat::invalidate_seat_cache(state, shift, membership.end_date, new_end).await;
    }
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1")
        .bind(membership.user_id)
        .fetch_one(&state.db)
        .await?;

    let gd_setting = settings::setting_for(state, "GRACE_DUES_CLEARED").await;
    if gd_setting.send_to_student {
        let msg = settings::apply_hindi(
            &format!("Your outstanding dues of Rs.{amount_cleared:.0} have been cleared and your membership is active again. - Target Zone Library Team"),
            &gd_setting, true,
        );
        notification::send_direct_message(
            state, &LogMeta::auto(user.id, nlog::GRACE_DUES_CLEARED),
            user.mobile.as_deref(), user.email.as_deref(), &msg,
        ).await;
    }

    let s = state.clone();
    let receipt_event = notification::PaymentReceiptInfo {
        user_id: membership.user_id,
        user_name: user.name.clone(),
        user_mobile: user.mobile.clone(),
        user_email: user.email.clone(),
        invoice_id,
        amount_paid: amount_cleared,
        amount_pending: remainder,
        plan_name: plan.name,
        seat_number: updated.seat_number.clone(),
        valid_upto: Some(new_end),
        payment_method: mode_label.into(),
    };
    tokio::spawn(async move {
        notification::send_payment_receipt_typed(&s, &receipt_event, "GRACE_DUES_CLEARED", None).await
    });

    Ok(())
}

// ── Feedback ──────────────────────────────────────────────────────────────────

pub async fn get_all_feedback(
    state: &Arc<AppState>,
    feedback_type: Option<&str>,
    status: Option<&str>,
) -> crate::error::Result<Vec<AdminFeedbackItem>> {
    sqlx::query_as::<_, AdminFeedbackItem>(
        r#"SELECT f.id, f.user_id,
                  u.name  AS student_name,
                  u.mobile AS student_mobile,
                  f."type" AS feedback_type,
                  f.subject, f.description, f.status, f.admin_notes,
                  f.created_at, f.updated_at
           FROM feedbacks f
           JOIN users u ON u.id = f.user_id
           WHERE ($1::text IS NULL OR f."type" = $1)
             AND ($2::text IS NULL OR f.status = $2)
           ORDER BY f.created_at DESC"#,
    )
    .bind(feedback_type)
    .bind(status)
    .fetch_all(&state.db)
    .await
    .map_err(AppError::Database)
}

/// Feedback progresses OPEN → UNDER_REVIEW → RESOLVED and never backward —
/// mirrors Java's `FeedbackAdminService.validateStatusTransition`.
fn validate_feedback_status_transition(current: &str, next: &str) -> crate::error::Result<()> {
    let valid = match current {
        "OPEN" => true,
        "UNDER_REVIEW" => matches!(next, "UNDER_REVIEW" | "RESOLVED"),
        "RESOLVED" => next == "RESOLVED",
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(AppError::BadRequest(format!(
            "Invalid status transition: {current} → {next}"
        )))
    }
}

pub async fn update_feedback(
    state: &Arc<AppState>,
    feedback_id: Uuid,
    req: &UpdateFeedbackRequest,
) -> crate::error::Result<crate::models::user::Feedback> {
    let normalized_status = match req.status.as_deref().map(str::trim) {
        Some(s) if !s.is_empty() => {
            let upper = s.to_uppercase();
            if !matches!(upper.as_str(), "OPEN" | "UNDER_REVIEW" | "RESOLVED") {
                return Err(AppError::BadRequest(
                    "Invalid status. Must be OPEN, UNDER_REVIEW, or RESOLVED".into(),
                ));
            }
            Some(upper)
        }
        _ => None,
    };

    if let Some(ref next) = normalized_status {
        let current: String = sqlx::query_scalar("SELECT status FROM feedbacks WHERE id = $1")
            .bind(feedback_id)
            .fetch_optional(&state.db)
            .await?
            .ok_or_else(|| AppError::NotFound("Feedback not found".into()))?;
        validate_feedback_status_transition(&current, next)?;
    }

    sqlx::query_as::<_, crate::models::user::Feedback>(
        "UPDATE feedbacks SET
            status     = COALESCE($2, status),
            admin_notes = COALESCE($3, admin_notes),
            updated_at = NOW()
         WHERE id = $1 RETURNING *",
    )
    .bind(feedback_id)
    .bind(normalized_status)
    .bind(req.admin_notes.as_deref().map(str::trim))
    .fetch_one(&state.db)
    .await
    .map_err(AppError::Database)
}

// ── Revenue ───────────────────────────────────────────────────────────────────

pub async fn get_revenue(
    state: &Arc<AppState>,
    from: NaiveDate,
    to: NaiveDate,
) -> crate::error::Result<RevenueReport> {
    let total: Option<Decimal> = sqlx::query_scalar(
        "SELECT SUM(amount) FROM payments WHERE status = 'SUCCESS'
         AND DATE(created_at) BETWEEN $1 AND $2",
    )
    .bind(from)
    .bind(to)
    .fetch_one(&state.db)
    .await?;

    let total_transactions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM payments WHERE status = 'SUCCESS' AND payment_gateway IS DISTINCT FROM 'ADJUSTMENT'
         AND DATE(created_at) BETWEEN $1 AND $2",
    )
    .bind(from)
    .bind(to)
    .fetch_one(&state.db)
    .await?;

    let daily_breakdown = sqlx::query_as::<_, DailyRevenue>(
        "SELECT DATE(created_at) as date, SUM(amount) as amount, COUNT(*) as count
         FROM payments WHERE status = 'SUCCESS'
         AND DATE(created_at) BETWEEN $1 AND $2
         GROUP BY DATE(created_at) ORDER BY date",
    )
    .bind(from)
    .bind(to)
    .fetch_all(&state.db)
    .await?;

    let half_day_revenue: Option<Decimal> = sqlx::query_scalar(
        "SELECT SUM(p.amount) FROM payments p
         JOIN memberships m ON m.id = p.membership_id
         JOIN membership_plans mp ON mp.id = m.plan_id
         WHERE p.status = 'SUCCESS' AND DATE(p.created_at) BETWEEN $1 AND $2
           AND mp.plan_type = 'HALF_DAY'",
    )
    .bind(from)
    .bind(to)
    .fetch_one(&state.db)
    .await?;

    let full_day_revenue: Option<Decimal> = sqlx::query_scalar(
        "SELECT SUM(p.amount) FROM payments p
         JOIN memberships m ON m.id = p.membership_id
         JOIN membership_plans mp ON mp.id = m.plan_id
         WHERE p.status = 'SUCCESS' AND DATE(p.created_at) BETWEEN $1 AND $2
           AND mp.plan_type = 'FULL_DAY'",
    )
    .bind(from)
    .bind(to)
    .fetch_one(&state.db)
    .await?;

    Ok(RevenueReport {
        from_date: from,
        to_date: to,
        total_revenue: total.unwrap_or_default(),
        total_transactions,
        half_day_revenue: half_day_revenue.unwrap_or_default(),
        full_day_revenue: full_day_revenue.unwrap_or_default(),
        daily_breakdown,
    })
}

pub async fn get_payment_breakdown(
    state: &Arc<AppState>,
    from: NaiveDate,
    to: NaiveDate,
) -> crate::error::Result<Vec<PaymentBreakdownItem>> {
    sqlx::query_as::<_, PaymentBreakdownItem>(
        "SELECT payment_gateway AS gateway, SUM(amount) AS amount, COUNT(*)::bigint AS count
         FROM payments WHERE status = 'SUCCESS' AND payment_gateway IS DISTINCT FROM 'ADJUSTMENT'
         AND DATE(created_at) BETWEEN $1 AND $2
         GROUP BY payment_gateway
         ORDER BY amount DESC",
    )
    .bind(from)
    .bind(to)
    .fetch_all(&state.db)
    .await
    .map_err(AppError::Database)
}

// ── Expenses ──────────────────────────────────────────────────────────────────

pub async fn get_expenses(
    state: &Arc<AppState>,
    year: i32,
    month: i32,
) -> crate::error::Result<Option<MonthlyExpenseWithItems>> {
    let Some(expense) = sqlx::query_as::<_, MonthlyExpense>(
        "SELECT * FROM monthly_expenses WHERE year = $1 AND month = $2",
    )
    .bind(year)
    .bind(month)
    .fetch_optional(&state.db)
    .await? else {
        return Ok(None);
    };

    let mut misc_items = sqlx::query_as::<_, MiscExpenseItem>(
        "SELECT * FROM misc_expense_items WHERE monthly_expense_id = $1 ORDER BY sort_order",
    )
    .bind(expense.id)
    .fetch_all(&state.db)
    .await?;

    // Migration fallback: a record saved before the itemized-breakdown feature
    // existed has a nonzero `miscellaneous` total but no misc_expense_items
    // rows — synthesize a single "General" line so the breakdown isn't just
    // empty. Matches Java's ExpenseService.toDto.
    if misc_items.is_empty() && expense.miscellaneous > Decimal::ZERO {
        misc_items.push(MiscExpenseItem {
            id: Uuid::nil(),
            monthly_expense_id: expense.id,
            description: "General".to_string(),
            amount: expense.miscellaneous,
            sort_order: None,
        });
    }

    // Matches Java's toDto: water cost is price × qty, and the misc total
    // comes only from `misc_items` (real breakdown or the synthesized legacy
    // fallback above) — `expense.miscellaneous` is a denormalized cache of
    // that same sum, not a separate line, so it must not also be added here.
    let total = expense.electricity_bill
        + expense.internet_bill
        + expense.water_tanker_price * Decimal::from(expense.water_tanker_qty)
        + misc_items.iter().map(|i| i.amount).sum::<Decimal>();

    Ok(Some(MonthlyExpenseWithItems { expense, misc_items, total }))
}

pub async fn save_expense(
    state: &Arc<AppState>,
    req: &SaveExpenseRequest,
) -> crate::error::Result<MonthlyExpenseWithItems> {
    let misc_total: Decimal = req.misc_items.as_ref()
        .map(|v| v.iter().map(|i| i.amount).sum())
        .unwrap_or_default();

    let expense = sqlx::query_as::<_, MonthlyExpense>(
        "INSERT INTO monthly_expenses (year, month, water_tanker_qty, water_tanker_price,
                                        electricity_bill, internet_bill, miscellaneous)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (year, month) DO UPDATE SET
            water_tanker_qty   = EXCLUDED.water_tanker_qty,
            water_tanker_price = EXCLUDED.water_tanker_price,
            electricity_bill   = EXCLUDED.electricity_bill,
            internet_bill      = EXCLUDED.internet_bill,
            miscellaneous      = EXCLUDED.miscellaneous,
            updated_at         = NOW()
         RETURNING *",
    )
    .bind(req.year)
    .bind(req.month)
    .bind(req.water_tanker_qty.unwrap_or(0))
    .bind(req.water_tanker_price.unwrap_or_default())
    .bind(req.electricity_bill.unwrap_or_default())
    .bind(req.internet_bill.unwrap_or_default())
    .bind(misc_total)
    .fetch_one(&state.db)
    .await?;

    sqlx::query("DELETE FROM misc_expense_items WHERE monthly_expense_id = $1")
        .bind(expense.id)
        .execute(&state.db)
        .await?;

    let mut misc_items = Vec::new();
    if let Some(ref req_items) = req.misc_items {
        for (i, item) in req_items.iter().enumerate() {
            let inserted = sqlx::query_as::<_, MiscExpenseItem>(
                "INSERT INTO misc_expense_items (id, monthly_expense_id, description, amount, sort_order)
                 VALUES (gen_random_uuid(), $1, $2, $3, $4) RETURNING *",
            )
            .bind(expense.id)
            .bind(&item.description)
            .bind(item.amount)
            .bind(i as i32)
            .fetch_one(&state.db)
            .await?;
            misc_items.push(inserted);
        }
    }

    let total = expense.electricity_bill
        + expense.internet_bill
        + expense.water_tanker_price * Decimal::from(expense.water_tanker_qty)
        + misc_items.iter().map(|i| i.amount).sum::<Decimal>();

    Ok(MonthlyExpenseWithItems { expense, misc_items, total })
}

// ── Scheduler (called by background tasks) ───────────────────────────────────

pub async fn run_expiry_reminder_job(state: Arc<AppState>) {
    tracing::info!("Running expiry reminder scheduler job");
    match send_scheduled_renewal_reminders(&state).await {
        Ok(n) => tracing::info!("Sent {n} renewal reminders"),
        Err(e) => tracing::error!("Reminder job error: {e}"),
    }
}

pub async fn run_mark_expired_job(state: Arc<AppState>) {
    tracing::info!("Running grace-transition scheduler job");
    match mark_expired_and_start_grace(&state).await {
        Ok(n) => tracing::info!("Grace transition: {n} membership(s) moved to GRACE"),
        Err(e) => tracing::error!("Grace transition job error: {e}"),
    }
}

/// Manual-trigger entry point for the admin "Cron Jobs" page — runs the same
/// logic as the daily scheduler and returns the count graced.
pub async fn run_expiry_check(state: &Arc<AppState>) -> crate::error::Result<i64> {
    mark_expired_and_start_grace(state).await
}

/// For every ACTIVE membership whose end_date has passed: if a QUEUED
/// renewal exists, the old membership simply expires and the queued one
/// activates (happy path, unchanged from before grace existed). Otherwise
/// the membership enters GRACE — dues_amount is set to the plan price and
/// the linked seat booking is held indefinitely (far-future sentinel) until
/// an admin releases the seat or the student/admin clears the dues.
pub async fn mark_expired_and_start_grace(state: &Arc<AppState>) -> crate::error::Result<i64> {
    let graced = start_grace_for_overdue(state).await?;
    let accrued = accrue_grace_dues(state).await?;
    if accrued > 0 {
        tracing::info!("grace_accrual: added missed-term dues to {accrued} GRACE membership(s)");
    }
    Ok(graced)
}

/// Adds one plan price to `dues_amount` for every plan term a GRACE
/// membership has entered since its dues were last billed (`dues_terms`).
/// Only ever adds — an admin's manual edit of `dues_amount` is kept, and
/// rows created before `dues_terms` existed (0) count as one term billed.
pub async fn accrue_grace_dues(state: &Arc<AppState>) -> crate::error::Result<i64> {
    let today = chrono::Local::now().date_naive();
    let rows = sqlx::query_as::<_, (Uuid, NaiveDate, i32, i32, Decimal)>(
        "SELECT m.id, m.end_date, m.dues_terms, p.duration_days, p.price
         FROM memberships m
         JOIN membership_plans p ON p.id = m.plan_id
         WHERE m.status = 'GRACE'",
    )
    .fetch_all(&state.db)
    .await?;

    let mut accrued = 0i64;
    for (mem_id, end_date, billed, duration_days, price) in rows {
        let billed = billed.max(1);
        let due = crate::services::membership::grace_terms_due(end_date, duration_days, today);
        if due <= billed {
            continue;
        }
        let added = price * Decimal::from(due - billed);
        // Guarded on the read values so a concurrent clear/edit wins.
        let res = sqlx::query(
            "UPDATE memberships
                SET dues_amount = COALESCE(dues_amount, 0) + $2, dues_terms = $3
              WHERE id = $1 AND status = 'GRACE' AND GREATEST(dues_terms, 1) = $4",
        )
        .bind(mem_id)
        .bind(added)
        .bind(due)
        .bind(billed)
        .execute(&state.db)
        .await?;
        if res.rows_affected() > 0 {
            accrued += 1;
            tracing::info!("Membership {mem_id}: {} missed term(s) added to GRACE dues (+Rs.{added})", due - billed);
        }
    }
    Ok(accrued)
}

async fn start_grace_for_overdue(state: &Arc<AppState>) -> crate::error::Result<i64> {
    let today = chrono::Local::now().date_naive();
    let far_future = NaiveDate::from_ymd_opt(9999, 12, 31).expect("valid sentinel date");

    let overdue = sqlx::query_as::<_, (Uuid, Uuid, Uuid, Option<String>, String)>(
        "SELECT m.id, m.user_id, m.plan_id, m.shift, u.name
         FROM memberships m
         JOIN users u ON u.id = m.user_id
         WHERE m.status = 'ACTIVE' AND m.end_date < $1",
    )
    .bind(today)
    .fetch_all(&state.db)
    .await?;

    if overdue.is_empty() {
        tracing::info!("grace_transition: no newly overdue memberships");
        return Ok(0);
    }

    let mut graced = 0i64;

    for (mem_id, user_id, plan_id, shift, name) in &overdue {
        let queued: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM memberships WHERE user_id = $1 AND status = 'QUEUED' ORDER BY created_at LIMIT 1",
        )
        .bind(user_id)
        .fetch_optional(&state.db)
        .await?;

        if let Some(queued_id) = queued {
            sqlx::query("UPDATE memberships SET status = 'EXPIRED' WHERE id = $1")
                .bind(mem_id)
                .execute(&state.db)
                .await?;
            let promoted = sqlx::query_as::<_, Membership>(
                "UPDATE memberships SET status = 'ACTIVE' WHERE id = $1 RETURNING *",
            )
            .bind(queued_id)
            .fetch_one(&state.db)
            .await?;

            // The queued renewal inherited its seat_number from the expiring
            // membership at queue time but never got its own seat_bookings row
            // (it stayed QUEUED through payment on purpose — see verify_payment).
            // Promoting it to ACTIVE without creating that row here leaves the
            // seat map/availability cache blind to a real, paying occupant.
            sqlx::query("UPDATE seat_bookings SET status = 'RELEASED' WHERE membership_id = $1 AND status = 'ACTIVE'")
                .bind(mem_id)
                .execute(&state.db)
                .await?;

            if let (Some(seat_num), Some(promoted_shift)) = (&promoted.seat_number, &promoted.shift) {
                if let Some(seat) = sqlx::query_as::<_, crate::models::seat::Seat>(
                    "SELECT * FROM seats WHERE seat_number = $1",
                )
                .bind(seat_num)
                .fetch_optional(&state.db)
                .await?
                {
                    sqlx::query(
                        "INSERT INTO seat_bookings (seat_id, user_id, membership_id, shift, booking_date, end_date)
                         VALUES ($1, $2, $3, $4, $5, $6)
                         ON CONFLICT (seat_id, shift, booking_date) DO UPDATE SET
                             status = 'ACTIVE', user_id = EXCLUDED.user_id,
                             membership_id = EXCLUDED.membership_id, end_date = EXCLUDED.end_date
                         WHERE seat_bookings.status != 'ACTIVE'",
                    )
                    .bind(seat.id)
                    .bind(user_id)
                    .bind(queued_id)
                    .bind(promoted_shift)
                    .bind(promoted.start_date)
                    .bind(promoted.end_date)
                    .execute(&state.db)
                    .await?;

                    crate::services::seat::invalidate_seat_cache(
                        state, promoted_shift, today, today + chrono::Duration::days(14),
                    )
                    .await;
                }
            }

            tracing::info!("Activated queued plan {queued_id} for user {user_id}");
            continue;
        }

        let plan = sqlx::query_as::<_, MembershipPlan>("SELECT * FROM membership_plans WHERE id = $1")
            .bind(plan_id)
            .fetch_one(&state.db)
            .await?;

        sqlx::query("UPDATE memberships SET status = 'GRACE', dues_amount = $2, dues_terms = 1 WHERE id = $1")
            .bind(mem_id)
            .bind(plan.price)
            .execute(&state.db)
            .await?;

        // Unlike mark_membership_grace (a single interactive admin action
        // that can reject outright), this is an unattended nightly sweep —
        // aborting the whole run over one problem membership isn't the right
        // response. The membership above still correctly enters GRACE with
        // dues owed either way; only the seat *hold* is skipped when holding
        // it indefinitely would double-book a seat a later tenant already
        // legitimately holds (e.g. an admin pre-booked the next student
        // before this one defaulted). That later tenant's own booking is
        // left completely untouched, and this membership's stale (already-
        // past) seat_booking simply stops mattering to any future-dated
        // availability query without needing further changes here.
        let current = sqlx::query_as::<_, Membership>("SELECT * FROM memberships WHERE id = $1")
            .bind(mem_id)
            .fetch_one(&state.db)
            .await?;
        if seat_conflict_on_extension(state, &current, far_future).await? {
            tracing::warn!(
                "grace_transition: membership {mem_id} entered GRACE with dues but its seat hold was \
skipped — seat {:?} already has a later legitimate booking",
                current.seat_number
            );
        } else {
            sqlx::query("UPDATE seat_bookings SET end_date = $2 WHERE membership_id = $1 AND status = 'ACTIVE'")
                .bind(mem_id)
                .bind(far_future)
                .execute(&state.db)
                .await?;
        }

        if let Some(shift) = shift {
            // Matches Java's ExpiryReminderScheduler.markExpiredAndStartGrace
            // (`today` .. `today + 14 days`) — the seat is now held
            // indefinitely, so nearby upcoming dates need busting too, not
            // just today.
            crate::services::seat::invalidate_seat_cache(state, shift, today, today + chrono::Duration::days(14)).await;
        }

        graced += 1;
        tracing::info!("Membership {mem_id} for '{name}' entered GRACE (dues Rs.{})", plan.price);

        let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&state.db)
            .await?;
        if let Some(user) = user {
            let s = state.clone();
            let uname = name.clone();
            let dues = plan.price;
            tokio::spawn(async move {
                let setting = settings::setting_for(&s, "MEMBERSHIP_GRACE").await;
                if setting.send_to_student {
                    let grace_days = settings::grace_days(&s).await;
                    let msg = settings::apply_hindi(
                        &format!(
                            "Hi {uname}, your library membership has expired with Rs.{dues:.0} in dues. \
You have {grace_days} day(s) grace period to clear your dues before your seat is released. - Target Zone Library Team"
                        ),
                        &setting, true,
                    );
                    notification::send_direct_message(
                        &s, &LogMeta::auto(user.id, nlog::MEMBERSHIP_GRACE),
                        user.mobile.as_deref(), user.email.as_deref(), &msg,
                    ).await;
                }
                if setting.send_to_admin && !s.config.admin_whatsapp.is_empty() {
                    let admin_msg = format!("Membership Grace Started: {uname} now owes Rs.{dues:.0} in dues.");
                    notification::send_whatsapp_to(&s, &s.config.admin_whatsapp.clone(), &admin_msg).await;
                }
            });
        }
    }

    tracing::info!("grace_transition: {graced} membership(s) moved to GRACE out of {} overdue", overdue.len());
    Ok(graced)
}

#[cfg(test)]
mod import_tests {
    use super::*;

    #[test]
    fn normalize_seat_number_strips_leading_zeros_after_letters() {
        assert_eq!(normalize_seat_number("A007"), "A7");
        assert_eq!(normalize_seat_number("b-14"), "B14");
        assert_eq!(normalize_seat_number(" c 3 "), "C3");
        assert_eq!(normalize_seat_number("D26"), "D26");
    }

    #[test]
    fn parse_import_fees_strips_non_numeric_characters() {
        assert_eq!(parse_import_fees("Rs 400.00"), Decimal::new(40000, 2));
        assert_eq!(parse_import_fees("400"), Decimal::new(400, 0));
        assert_eq!(parse_import_fees(""), Decimal::ZERO);
        assert_eq!(parse_import_fees("₹1,200"), Decimal::new(1200, 0));
    }

    #[test]
    fn translate_java_date_pattern_maps_common_tokens() {
        assert_eq!(translate_java_date_pattern("dd/MM/yyyy"), "%d/%m/%Y");
        assert_eq!(translate_java_date_pattern("M-d-yyyy"), "%m-%d-%Y");
        assert_eq!(translate_java_date_pattern("yy/MM/dd"), "%y/%m/%d");
    }

    #[test]
    fn extract_date_format_hint_reads_parenthesized_pattern() {
        assert_eq!(
            extract_date_format_hint("Date (dd/MM/yyyy)").as_deref(),
            Some("%d/%m/%Y")
        );
        assert_eq!(extract_date_format_hint("Join Date"), None);
    }

    #[test]
    fn parse_import_date_falls_back_across_formats() {
        assert_eq!(
            parse_import_date("15/06/2026", None).unwrap(),
            NaiveDate::from_ymd_opt(2026, 6, 15).unwrap()
        );
        assert_eq!(
            parse_import_date("2026-06-15", None).unwrap(),
            NaiveDate::from_ymd_opt(2026, 6, 15).unwrap()
        );
        assert_eq!(
            parse_import_date("06-15-2026", None).unwrap(),
            NaiveDate::from_ymd_opt(2026, 6, 15).unwrap()
        );
    }

    #[test]
    fn parse_import_date_blank_defaults_to_today() {
        let today = chrono::Local::now().date_naive();
        assert_eq!(parse_import_date("", None).unwrap(), today);
    }

    #[test]
    fn parse_import_date_uses_header_hint_first() {
        // "05/06/2026" is ambiguous (day/month or month/day); the hint must win.
        let d = parse_import_date("05/06/2026", Some("%d/%m/%Y")).unwrap();
        assert_eq!(d, NaiveDate::from_ymd_opt(2026, 6, 5).unwrap());
    }

    #[test]
    fn parse_import_date_unparseable_is_an_error() {
        assert!(parse_import_date("not-a-date", None).is_err());
    }

    #[test]
    fn parse_csv_rows_splits_fixed_columns() {
        let csv = "S.No,Name,Phone,Fees,Date,Seat\n1,Ravi Kumar,9876543210,400,15/06/2026,A7\n";
        let rows = parse_csv_rows(csv.as_bytes()).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1][1], "Ravi Kumar");
        assert_eq!(rows[1][2], "9876543210");
        assert_eq!(rows[1][5], "A7");
    }
}

#[cfg(test)]
mod feedback_status_tests {
    use super::validate_feedback_status_transition;

    #[test]
    fn open_can_transition_to_any_status() {
        assert!(validate_feedback_status_transition("OPEN", "OPEN").is_ok());
        assert!(validate_feedback_status_transition("OPEN", "UNDER_REVIEW").is_ok());
        assert!(validate_feedback_status_transition("OPEN", "RESOLVED").is_ok());
    }

    #[test]
    fn under_review_can_stay_or_resolve_but_not_reopen() {
        assert!(validate_feedback_status_transition("UNDER_REVIEW", "UNDER_REVIEW").is_ok());
        assert!(validate_feedback_status_transition("UNDER_REVIEW", "RESOLVED").is_ok());
        assert!(validate_feedback_status_transition("UNDER_REVIEW", "OPEN").is_err());
    }

    #[test]
    fn resolved_is_terminal() {
        assert!(validate_feedback_status_transition("RESOLVED", "RESOLVED").is_ok());
        assert!(validate_feedback_status_transition("RESOLVED", "OPEN").is_err());
        assert!(validate_feedback_status_transition("RESOLVED", "UNDER_REVIEW").is_err());
    }
}
