export type ProxyJobWsEvent =
    | { type: 'job_accepted', jobId: string }
    | { type: 'upstream_headers', status: number, headers: Record<string, string> }
    | { type: 'chunk', dataBase64: string }
    | { type: 'error', status?: number, message: string }
    | { type: 'done' }
    | { type: 'ping', ts: number };

export function parseProxyJobWsEvent(raw: string): ProxyJobWsEvent | null {
    try {
        const parsed = JSON.parse(raw) as ProxyJobWsEvent;
        if (!parsed || typeof parsed !== 'object' || typeof parsed.type !== 'string') {
            return null;
        }
        return parsed;
    } catch {
        return null;
    }
}

export function decodeProxyJobWsChunk(dataBase64: string): Uint8Array {
    return Buffer.from(dataBase64, 'base64');
}

export function formatProxyStreamErrorMessage(status: number | undefined, message: string): string {
    const text = message ?? '';
    if (status === 504 || status === 524 || text.includes('Cloudflare') || text.includes('Gateway time-out') || text.includes('A timeout occurred')) {
        return `Cloudflare/origin timeout (${status ?? 'unknown'}). The origin server did not start sending response in time.`;
    }
    return text || `Proxy stream failed (${status ?? 'unknown'})`;
}

/** The relay may have already sent the provider request. */
export class ProxyJobRequestError extends Error {}

// Both local servers limit the base64 field to 8 MiB, or 6 MiB before encoding.
const maxProxyJobBodyBytes = 6 * 1024 * 1024

export async function fetchProxyJobWs(url: string, auth: string, arg: {
    method: string,
    headers: Record<string, string>,
    body?: Uint8Array,
    signal?: AbortSignal,
    requestTimeoutMs?: number,
}): Promise<Response | null> {
    arg.signal?.throwIfAborted()
    if (arg.body && arg.body.byteLength > maxProxyJobBodyBytes) return null
    let admission: Response
    try {
        admission = await fetch('/proxy-stream-jobs', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json', 'risu-auth': auth },
            body: JSON.stringify({
                url,
                method: arg.method,
                headers: arg.headers,
                bodyBase64: arg.body ? Buffer.from(arg.body).toString('base64') : '',
                timeoutMs: arg.requestTimeoutMs,
                heartbeatSec: 15,
            }),
            signal: arg.signal,
        })
    } catch (cause) {
        arg.signal?.throwIfAborted()
        throw new ProxyJobRequestError('Could not confirm whether the local proxy started the model request.', { cause })
    }

    if (admission.status === 404 || admission.status === 405) {
        void admission.body?.cancel().catch(() => {})
        return null
    }
    if (!admission.ok) {
        const detail = await admission.text().catch(() => '')
        throw new ProxyJobRequestError(`Failed to create proxy stream job (${admission.status})${detail ? `: ${detail}` : ''}`)
    }
    const job = await admission.json().catch(() => null)
    if (typeof job?.jobId !== 'string' || !job.jobId.trim()) {
        arg.signal?.throwIfAborted()
        throw new ProxyJobRequestError('The local proxy did not return a valid model job ID.')
    }

    const path = `/proxy-stream-jobs/${encodeURIComponent(job.jobId)}`
    const cancelJob = () => {
        void fetch(path, { method: 'DELETE', headers: { 'risu-auth': auth } }).catch(() => {})
    }
    if (arg.signal?.aborted) {
        cancelJob()
        arg.signal.throwIfAborted()
    }
    const protocol = location.protocol === 'https:' ? 'wss:' : 'ws:'
    let ws: WebSocket
    try {
        ws = new WebSocket(`${protocol}//${location.host}${path}/ws?risu-auth=${encodeURIComponent(auth)}`)
    } catch (cause) {
        cancelJob()
        throw new ProxyJobRequestError('Could not open the local proxy WebSocket.', { cause })
    }

    return new Promise<Response>((resolve, reject) => {
        let completed = false
        let responseStarted = false
        let streamController!: ReadableStreamDefaultController<Uint8Array>
        const stream = new ReadableStream<Uint8Array>({
            start(controller) { streamController = controller },
            cancel() { finish(true) },
        })

        function finish(cancel: boolean) {
            if (completed) return false
            completed = true
            arg.signal?.removeEventListener('abort', abort)
            ws.close()
            if (cancel) cancelJob()
            return true
        }

        function fail(error: unknown, cancel = true) {
            if (!finish(cancel)) return
            if (responseStarted) streamController.error(error)
            else reject(error)
        }

        function abort() {
            fail(arg.signal?.reason ?? new DOMException('Aborted', 'AbortError'))
        }

        ws.onmessage = (event) => {
            if (completed || typeof event.data !== 'string') return
            const message = parseProxyJobWsEvent(event.data)
            switch (message?.type) {
                case 'upstream_headers':
                    if (responseStarted) break
                    try {
                        const body = [204, 205, 304].includes(message.status) ? null : stream
                        const response = new Response(body, { status: message.status, headers: message.headers })
                        responseStarted = true
                        resolve(response)
                    } catch (cause) {
                        fail(new ProxyJobRequestError('Could not open the local proxy response.', { cause }))
                    }
                    break
                case 'chunk':
                    streamController.enqueue(decodeProxyJobWsChunk(message.dataBase64))
                    break
                case 'error':
                    fail(new ProxyJobRequestError(formatProxyStreamErrorMessage(message.status, message.message)), false)
                    break
                case 'done':
                    if (!responseStarted) {
                        fail(new ProxyJobRequestError('The local proxy finished before sending a model response.'), false)
                    } else if (finish(false)) {
                        streamController.close()
                    }
                    break
            }
        }
        ws.onerror = () => fail(new ProxyJobRequestError('The local proxy WebSocket connection failed.'))
        ws.onclose = () => fail(new ProxyJobRequestError('The local proxy WebSocket closed before the model response finished.'))
        arg.signal?.addEventListener('abort', abort, { once: true })
        if (arg.signal?.aborted) abort()
    })
}
