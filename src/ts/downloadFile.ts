import { isTauriAndroid } from "./platform"

export async function downloadFile(name: string, dat: Uint8Array | ArrayBuffer | string) {
    if (typeof (dat) === 'string') {
        dat = Buffer.from(dat, 'utf-8')
    }
    const data = new Uint8Array(dat)
    const downloadURL = (data: string, fileName: string) => {
        const a = document.createElement('a')
        a.href = data
        a.download = fileName
        document.body.appendChild(a)
        a.style.display = 'none'
        a.click()
        a.remove()
    }

    if (isTauriAndroid) {
        const res = await fetch('/__client/download', {
            method: 'POST',
            headers: { 'x-download-filename': encodeURIComponent(name) },
            body: data,
        })
        const payload = await res.json().catch(() => null)
        if (!res.ok) {
            throw new Error(payload?.error || `Download failed (HTTP ${res.status})`)
        }
        if (typeof payload?.url !== 'string' || !payload.url.startsWith('/__client/download/')) {
            throw new Error('Download failed: missing staged file URL')
        }
        downloadURL(payload.url, typeof payload.filename === 'string' ? payload.filename : name)
        return
    }

    const blob = new Blob([data], { type: 'application/octet-stream' })
    const url = URL.createObjectURL(blob)

    downloadURL(url, name)

    setTimeout(() => {
        URL.revokeObjectURL(url)
    }, 10000)
}
