-- Grace dues now accrue: each plan term a GRACE membership stays unpaid adds
-- another plan price to dues_amount (previously it was fixed at one term no
-- matter how long the student went without paying). dues_terms counts how
-- many terms dues_amount already includes, so the nightly sweep only adds the
-- newly missed ones and an admin's manual edit of dues_amount isn't
-- overwritten. Clearing dues extends end_date by this many terms.
--
-- 0 = no dues billed. Existing GRACE rows were billed exactly one term.
ALTER TABLE memberships ADD COLUMN IF NOT EXISTS dues_terms INT NOT NULL DEFAULT 0;

UPDATE memberships SET dues_terms = 1 WHERE status = 'GRACE' AND dues_terms = 0;
