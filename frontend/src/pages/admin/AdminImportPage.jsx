import { useEffect, useRef, useState } from 'react'
import { Link } from 'react-router-dom'
import { useTranslation } from 'react-i18next'
import api from '../../services/api'
import toast from 'react-hot-toast'
import CropPhotoModal from '../../components/CropPhotoModal'

const EMPTY_FORM = { name: '', phone: '' }

export default function AdminImportPage() {
    const { t } = useTranslation()
    const inputRef  = useRef(null)
    const cameraRef = useRef(null)

    const [file,      setFile]      = useState(null)
    const [dragging,  setDragging]  = useState(false)
    const [uploading, setUploading] = useState(false)
    const [result,    setResult]    = useState(null)
    const [error,     setError]     = useState(null)

    const [form,        setForm]        = useState(EMPTY_FORM)
    const [submitting,  setSubmitting]  = useState(false)
    const [formError,   setFormError]   = useState(null)

    // Live duplicate check on the mobile number: the add endpoints are
    // find-or-create by mobile, so a reused number silently matches (and
    // re-photos) the existing student instead of adding a new one.
    // { state: 'idle' | 'checking' | 'available' | 'taken' | 'error', student? }
    const [phoneCheck, setPhoneCheck] = useState({ state: 'idle' })

    useEffect(() => {
        const phone = form.phone
        if (phone.length !== 10) { setPhoneCheck({ state: 'idle' }); return }
        setPhoneCheck({ state: 'checking' })
        let cancelled = false
        const timer = setTimeout(() => {
            api.get('/admin/students', { params: { page: 0, size: 10, search: phone } })
                .then(r => {
                    if (cancelled) return
                    const match = (r.data.data?.students || []).find(s => s.mobile === phone)
                    setPhoneCheck(match ? { state: 'taken', student: match } : { state: 'available' })
                })
                .catch(() => { if (!cancelled) setPhoneCheck({ state: 'error' }) })
        }, 300)
        return () => { cancelled = true; clearTimeout(timer) }
    }, [form.phone])

    const [photo,         setPhoto]        = useState(null)  // cropped Blob
    const [photoPreview,  setPhotoPreview] = useState(null)  // object URL
    const [rawPhotoSrc,   setRawPhotoSrc]  = useState(null)  // object URL of the just-captured, uncropped photo

    const accept = '.csv,.xlsx,.xls'

    const pickFile = f => {
        if (!f) return
        setFile(f)
        setResult(null)
        setError(null)
    }

    const onDrop = e => {
        e.preventDefault()
        setDragging(false)
        pickFile(e.dataTransfer.files[0])
    }

    const onSubmit = async () => {
        if (!file) return
        setUploading(true)
        setError(null)
        try {
            const fd = new FormData()
            fd.append('file', file)
            const res = await api.post('/admin/students/import', fd, {
                headers: { 'Content-Type': 'multipart/form-data' },
            })
            const data = res.data.data
            setResult(data)
            if (data.skipped === 0) {
                toast.success(t('adminImport.successAll', { count: data.imported }))
            } else {
                toast(t('adminImport.partialSuccess', { imported: data.imported, total: data.totalRows }))
            }
        } catch (e) {
            const msg = e.response?.data?.message || t('adminImport.uploadFailed')
            setError(msg)
            toast.error(msg)
        } finally {
            setUploading(false)
        }
    }

    const onManualSubmit = async e => {
        e.preventDefault()
        setFormError(null)
        setSubmitting(true)
        try {
            if (photo) {
                const fd = new FormData()
                fd.append('name', form.name.trim())
                fd.append('phone', form.phone.trim())
                fd.append('photo', photo, 'photo.jpg')
                await api.post('/admin/students/import/single-with-photo', fd, {
                    headers: { 'Content-Type': 'multipart/form-data' },
                })
            } else {
                await api.post('/admin/students/import/single', {
                    name:  form.name.trim(),
                    phone: form.phone.trim(),
                })
            }
            toast.success(t('adminImport.manual.success'))
            setForm(EMPTY_FORM)
            clearPhoto()
        } catch (err) {
            const msg = err.response?.data?.message || 'Failed to add student'
            setFormError(msg)
            toast.error(msg)
        } finally {
            setSubmitting(false)
        }
    }

    const field = (key, value) => setForm(f => ({ ...f, [key]: value }))

    const onCameraFile = e => {
        const f = e.target.files?.[0]
        e.target.value = '' // allow re-selecting the same shot (e.g. after retake)
        if (!f) return
        setRawPhotoSrc(url => { if (url) URL.revokeObjectURL(url); return URL.createObjectURL(f) })
    }

    const closeCrop = () => {
        setRawPhotoSrc(url => { if (url) URL.revokeObjectURL(url); return null })
    }

    const onCropConfirm = blob => {
        setPhoto(blob)
        setPhotoPreview(url => {
            if (url) URL.revokeObjectURL(url)
            return URL.createObjectURL(blob)
        })
        closeCrop()
    }

    const clearPhoto = () => {
        setPhoto(null)
        setPhotoPreview(url => { if (url) URL.revokeObjectURL(url); return null })
    }

    return (
        <div className="max-w-3xl mx-auto">
            {/* ── Manual entry form ──────────────────────────────────────────── */}
            <div className="border-b border-primary-700/30 pb-8 mb-8">
                <div className="mb-5">
                    <h2 className="section-title">{t('adminImport.manual.title')}</h2>
                    <p className="text-primary-400 text-sm">{t('adminImport.manual.subtitle')}</p>
                </div>

                <form onSubmit={onManualSubmit} className="card p-6 space-y-4">
                    <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                        <div>
                            <label className="label">{t('adminImport.manual.name')} *</label>
                            <input
                                className="input w-full"
                                placeholder={t('adminImport.manual.namePlaceholder')}
                                value={form.name}
                                onChange={e => field('name', e.target.value)}
                                required
                            />
                        </div>
                        <div>
                            <label className="label">{t('adminImport.manual.phone')} *</label>
                            <input
                                className="input w-full"
                                placeholder={t('adminImport.manual.phonePlaceholder')}
                                value={form.phone}
                                onChange={e => field('phone', e.target.value.replace(/[^0-9]/g, ''))}
                                maxLength={10}
                                required
                            />
                            {phoneCheck.state === 'checking' && (
                                <p className="mt-1 text-xs text-primary-400">{t('adminImport.manual.phoneChecking')}</p>
                            )}
                            {phoneCheck.state === 'available' && (
                                <p className="mt-1 text-xs text-emerald-400 flex items-center gap-1">
                                    <span aria-hidden="true">✓</span> {t('adminImport.manual.phoneAvailable')}
                                </p>
                            )}
                            {phoneCheck.state === 'taken' && (
                                <p className="mt-1 text-xs text-red-400 flex items-center gap-1 flex-wrap">
                                    <span aria-hidden="true">✕</span> {t('adminImport.manual.phoneTaken')}{' '}
                                    <Link
                                        to={`/admin/students/${phoneCheck.student.id}`}
                                        className="underline font-medium hover:text-red-300"
                                    >
                                        {phoneCheck.student.name}
                                    </Link>
                                </p>
                            )}
                            {phoneCheck.state === 'error' && (
                                <p className="mt-1 text-xs text-amber-400">{t('adminImport.manual.phoneCheckFailed')}</p>
                            )}
                        </div>
                    </div>

                    <div>
                        <label className="label">{t('adminImport.manual.photo.label')}</label>
                        <div className="flex items-center gap-4">
                            {photoPreview ? (
                                <img src={photoPreview} alt="" className="w-16 h-16 rounded-full object-cover border-2 border-primary-700/40" />
                            ) : (
                                <div className="w-16 h-16 rounded-full bg-primary-800/60 border-2 border-primary-700/30 flex items-center justify-center text-2xl">
                                    📷
                                </div>
                            )}
                            <input
                                ref={cameraRef}
                                type="file"
                                accept="image/*"
                                capture="environment"
                                className="hidden"
                                onChange={onCameraFile}
                            />
                            <button
                                type="button"
                                onClick={() => cameraRef.current?.click()}
                                className="btn-outline text-sm px-4 py-2"
                            >
                                {photoPreview ? t('adminImport.manual.photo.retakeAction') : t('adminImport.manual.photo.takeAction')}
                            </button>
                            {photoPreview && (
                                <button type="button" onClick={clearPhoto} className="text-primary-500 text-xs hover:text-red-400 transition-colors">
                                    {t('adminImport.manual.photo.remove')}
                                </button>
                            )}
                        </div>
                    </div>

                    {formError && (
                        <p className="text-red-400 text-sm">{formError}</p>
                    )}

                    <button
                        type="submit"
                        disabled={submitting || phoneCheck.state === 'taken' || phoneCheck.state === 'checking'}
                        className="btn-primary py-2 px-6 disabled:opacity-40 disabled:cursor-not-allowed"
                    >
                        {submitting ? t('adminImport.manual.submitting') : t('adminImport.manual.submit')}
                    </button>
                </form>
            </div>

            <div className="mb-6">
                <h1 className="page-header">{t('adminImport.title')}</h1>
                <p className="text-primary-400">{t('adminImport.subtitle')}</p>
            </div>

            {/* Format hint */}
            <div className="card p-4 mb-6 border-blue-500/20 bg-blue-500/5">
                <p className="text-blue-300 text-sm">
                    <span className="font-semibold">📋 Format: </span>
                    {t('adminImport.format')}
                </p>
            </div>

            {/* Drop zone */}
            <div
                className={`card p-10 mb-4 text-center cursor-pointer border-2 border-dashed transition-all
                    ${dragging ? 'border-amber-500/60 bg-amber-500/5' : 'border-primary-600/40 hover:border-amber-500/30 hover:bg-amber-500/3'}`}
                onClick={() => inputRef.current?.click()}
                onDragOver={e => { e.preventDefault(); setDragging(true) }}
                onDragLeave={() => setDragging(false)}
                onDrop={onDrop}
            >
                <input
                    ref={inputRef}
                    type="file"
                    accept={accept}
                    className="hidden"
                    onChange={e => pickFile(e.target.files[0])}
                />
                <div className="text-4xl mb-3">{file ? '📄' : '⬆️'}</div>
                {file ? (
                    <>
                        <p className="text-white font-medium">{file.name}</p>
                        <p className="text-primary-400 text-sm mt-1">{(file.size / 1024).toFixed(1)} KB</p>
                        <button
                            onClick={e => { e.stopPropagation(); setFile(null); setResult(null) }}
                            className="mt-2 text-xs text-primary-500 hover:text-red-400 transition-colors"
                        >
                            ✕ Remove
                        </button>
                    </>
                ) : (
                    <>
                        <p className="text-primary-300">{t('adminImport.dropzone')}</p>
                        <p className="text-primary-500 text-sm mt-1">{t('adminImport.accepts')}</p>
                    </>
                )}
            </div>

            <button
                onClick={onSubmit}
                disabled={!file || uploading}
                className="btn-primary w-full py-3 text-base mb-8 disabled:opacity-40 disabled:cursor-not-allowed"
            >
                {uploading ? t('adminImport.uploading') : t('adminImport.upload')}
            </button>

            {error && (
                <div className="card p-4 mb-6 border-red-500/30 bg-red-500/10">
                    <p className="text-red-400 text-sm font-medium">Import failed: {error}</p>
                </div>
            )}

            {/* Results */}
            {result && (
                <div className="space-y-4 mb-10">
                    <h2 className="section-title">{t('adminImport.results')}</h2>

                    <div className="grid grid-cols-3 gap-4">
                        <div className="card p-4 text-center bg-gradient-to-br from-blue-500/10 to-transparent border-blue-500/20">
                            <p className="text-blue-400 text-xs uppercase tracking-widest mb-1">{t('adminImport.total')}</p>
                            <p className="text-3xl font-bold text-white">{result.totalRows}</p>
                        </div>
                        <div className="card p-4 text-center bg-gradient-to-br from-emerald-500/10 to-transparent border-emerald-500/20">
                            <p className="text-emerald-400 text-xs uppercase tracking-widest mb-1">{t('adminImport.imported')}</p>
                            <p className="text-3xl font-bold text-emerald-400">{result.imported}</p>
                        </div>
                        <div className={`card p-4 text-center bg-gradient-to-br to-transparent
                            ${result.skipped > 0 ? 'from-red-500/10 border-red-500/20' : 'from-primary-700/20 border-primary-600/20'}`}>
                            <p className={`text-xs uppercase tracking-widest mb-1 ${result.skipped > 0 ? 'text-red-400' : 'text-primary-400'}`}>
                                {t('adminImport.skipped')}
                            </p>
                            <p className={`text-3xl font-bold ${result.skipped > 0 ? 'text-red-400' : 'text-primary-500'}`}>
                                {result.skipped}
                            </p>
                        </div>
                    </div>

                    {result.errors?.length > 0 && (
                        <div className="card p-0 overflow-hidden">
                            <div className="p-4 border-b border-primary-700/30">
                                <h3 className="text-white font-semibold">{t('adminImport.errorsTitle')}</h3>
                            </div>
                            <div className="overflow-x-auto">
                                <table className="w-full text-sm">
                                    <thead>
                                        <tr className="border-b border-primary-700/30">
                                            <th className="text-left p-3 text-primary-400 font-medium">{t('adminImport.row')}</th>
                                            <th className="text-left p-3 text-primary-400 font-medium">{t('adminImport.name')}</th>
                                            <th className="text-left p-3 text-primary-400 font-medium">{t('adminImport.phone')}</th>
                                            <th className="text-left p-3 text-primary-400 font-medium">{t('adminImport.reason')}</th>
                                        </tr>
                                    </thead>
                                    <tbody>
                                        {result.errors.map((err, i) => (
                                            <tr key={i} className="border-b border-primary-700/20 last:border-0">
                                                <td className="p-3 text-primary-300 font-mono">{err.row}</td>
                                                <td className="p-3 text-white">{err.name || '—'}</td>
                                                <td className="p-3 text-primary-300 font-mono">{err.phone || '—'}</td>
                                                <td className="p-3 text-red-400">{err.reason}</td>
                                            </tr>
                                        ))}
                                    </tbody>
                                </table>
                            </div>
                        </div>
                    )}
                </div>
            )}

            {rawPhotoSrc && (
                <CropPhotoModal
                    imageSrc={rawPhotoSrc}
                    onConfirm={onCropConfirm}
                    onCancel={closeCrop}
                    onRetake={() => { closeCrop(); cameraRef.current?.click() }}
                />
            )}
        </div>
    )
}
