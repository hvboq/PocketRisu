import { afterEach, describe, expect, it, vi } from 'vitest'

import {
    decodeProxyJobWsChunk,
    fetchProxyJobWs,
    formatProxyStreamErrorMessage,
    parseProxyJobWsEvent,
    ProxyJobRequestError,
    type ProxyJobWsEvent,
} from './proxyJobWs'

describe('parseProxyJobWsEvent', () => {
    it('parses valid proxy job events', () => {
        const event = parseProxyJobWsEvent(JSON.stringify({
            type: 'chunk',
            dataBase64: Buffer.from('hello', 'utf-8').toString('base64')
        }))
        expect(event).not.toBeNull()
        expect(event?.type).toBe('chunk')
    })

    it('returns null for invalid input', () => {
        expect(parseProxyJobWsEvent('not-json')).toBeNull()
        expect(parseProxyJobWsEvent(JSON.stringify({ nope: 1 }))).toBeNull()
    })
})

describe('decodeProxyJobWsChunk', () => {
    it('decodes base64 payload into bytes', () => {
        const bytes = decodeProxyJobWsChunk(Buffer.from('abc', 'utf-8').toString('base64'))
        expect(new TextDecoder().decode(bytes)).toBe('abc')
    })
})

describe('formatProxyStreamErrorMessage', () => {
    it('maps cloudflare/origin timeout errors to clear message', () => {
        const msg = formatProxyStreamErrorMessage(504, '<!DOCTYPE html><title>Gateway time-out</title>')
        expect(msg).toContain('Cloudflare/origin timeout')
    })

    it('passes through non-timeout messages', () => {
        expect(formatProxyStreamErrorMessage(400, 'bad request')).toBe('bad request')
    })
})

describe('fetchProxyJobWs', () => {
    afterEach(() => vi.unstubAllGlobals())

    function relay(admission: Response | Error = Response.json({ jobId: 'job-1' })) {
        const fetchMock = vi.fn<typeof fetch>().mockResolvedValue(Response.json({ success: true }))
        if (admission instanceof Error) fetchMock.mockRejectedValueOnce(admission)
        else fetchMock.mockResolvedValueOnce(admission)
        vi.stubGlobal('fetch', fetchMock)
        vi.stubGlobal('location', { protocol: 'http:', host: 'app.test' })

        let connect!: (socket: Socket) => void
        const connected = new Promise<Socket>(resolve => { connect = resolve })
        class Socket {
            close = vi.fn()
            onerror?: () => void
            onclose?: () => void
            onmessage?: (event: { data: string }) => void

            constructor(readonly url: string) { connect(this) }

            emit(message: ProxyJobWsEvent) {
                this.onmessage?.({ data: JSON.stringify(message) })
            }

            headers() {
                this.emit({ type: 'upstream_headers', status: 200, headers: { 'content-type': 'text/event-stream' } })
            }
        }
        vi.stubGlobal('WebSocket', Socket)
        return {
            connected,
            fetchMock,
            request: (options: { signal?: AbortSignal, body?: Uint8Array } = {}) => fetchProxyJobWs('http://localhost/model', 'test-auth', {
                method: 'POST',
                headers: {},
                ...options,
            }),
        }
    }

    it.each([404, 405])('allows fallback after create returns %i', async status => {
        const { request, fetchMock } = relay(new Response(null, { status }))
        await expect(request()).resolves.toBeNull()
        expect(fetchMock).toHaveBeenCalledTimes(1)
    })

    it('skips WebSocket admission for bodies over 6 MiB', async () => {
        const { request, fetchMock } = relay()
        const body = new Uint8Array(6 * 1024 * 1024 + 1)
        await expect(request({ body })).resolves.toBeNull()
        expect(fetchMock).not.toHaveBeenCalled()
    })

    it.each([
        ['a rejected create request', new TypeError('connection lost')],
        ['an invalid create response', new Response('<html>Proxy</html>')],
        ['a missing job ID', Response.json({})],
        ['a create response with status 500', Response.json({ error: 'server error' }, { status: 500 })],
    ])('refuses fallback after %s', async (_reason, admission) => {
        const { request, fetchMock } = relay(admission)
        await expect(request()).rejects.toBeInstanceOf(ProxyJobRequestError)
        expect(fetchMock).toHaveBeenCalledTimes(1)
    })

    it('rejects and cancels once when the socket fails before upstream headers', async () => {
        const { request, connected, fetchMock } = relay()
        const rejected = expect(request()).rejects.toBeInstanceOf(ProxyJobRequestError)
        const socket = await connected
        socket.onerror?.()
        socket.onclose?.()

        await rejected
        expect(socket.close).toHaveBeenCalledTimes(1)
        expect(fetchMock).toHaveBeenCalledTimes(2)
        expect(fetchMock).toHaveBeenLastCalledWith('/proxy-stream-jobs/job-1', {
            method: 'DELETE',
            headers: { 'risu-auth': 'test-auth' },
        })
    })

    it('errors the body and cancels once when the socket fails after a partial reply', async () => {
        const { request, connected, fetchMock } = relay()
        const response = request()
        const socket = await connected
        socket.headers()
        const reader = (await response)!.body!.getReader()
        const bytes = Buffer.from('partial')
        socket.emit({ type: 'chunk', dataBase64: bytes.toString('base64') })
        await expect(reader.read()).resolves.toEqual({ done: false, value: bytes })
        const rejected = expect(reader.read()).rejects.toBeInstanceOf(ProxyJobRequestError)
        socket.onerror?.()
        socket.onclose?.()

        await rejected
        expect(socket.close).toHaveBeenCalledTimes(1)
        expect(fetchMock).toHaveBeenCalledTimes(2)
        expect(fetchMock).toHaveBeenLastCalledWith('/proxy-stream-jobs/job-1', {
            method: 'DELETE',
            headers: { 'risu-auth': 'test-auth' },
        })
    })

    it('closes the socket and returns EOF on done without cancelling the job', async () => {
        const { request, connected, fetchMock } = relay()
        const response = request()
        const socket = await connected
        socket.headers()
        const reply = await response
        socket.emit({ type: 'chunk', dataBase64: Buffer.from('hello').toString('base64') })
        socket.emit({ type: 'done' })
        socket.onclose?.()

        await expect(reply!.text()).resolves.toBe('hello')
        expect(socket.close).toHaveBeenCalledTimes(1)
        expect(fetchMock).toHaveBeenCalledTimes(1)
        expect(fetchMock).toHaveBeenCalledWith('/proxy-stream-jobs', expect.objectContaining({
            method: 'POST',
            headers: { 'Content-Type': 'application/json', 'risu-auth': 'test-auth' },
        }))
        expect(socket.url).toBe('ws://app.test/proxy-stream-jobs/job-1/ws?risu-auth=test-auth')
    })

    it.each([204, 205, 304])('preserves a bodyless upstream %i response without cancelling', async status => {
        const { request, connected, fetchMock } = relay()
        const response = request()
        const socket = await connected
        socket.emit({ type: 'upstream_headers', status, headers: {} })
        socket.emit({ type: 'done' })
        socket.onclose?.()

        const reply = await response
        expect(reply?.status).toBe(status)
        expect(reply?.body).toBeNull()
        expect(socket.close).toHaveBeenCalledTimes(1)
        expect(fetchMock).toHaveBeenCalledTimes(1)
    })

    it('aborts an active stream and sends DELETE without the aborted signal', async () => {
        const { request, connected, fetchMock } = relay()
        const abort = new AbortController()
        const response = request({ signal: abort.signal })
        const socket = await connected
        socket.headers()
        const reader = (await response)!.body!.getReader()
        const rejected = expect(reader.read()).rejects.toMatchObject({ name: 'AbortError' })
        abort.abort()
        socket.onclose?.()

        await rejected
        expect(socket.close).toHaveBeenCalledTimes(1)
        expect(fetchMock).toHaveBeenCalledTimes(2)
        expect(fetchMock).toHaveBeenLastCalledWith('/proxy-stream-jobs/job-1', {
            method: 'DELETE',
            headers: { 'risu-auth': 'test-auth' },
        })
    })
})
