import { afterEach, describe, expect, test, vi } from 'vitest'
import { get } from 'svelte/store'

const mocks = vi.hoisted(() => ({
    db: { nodeOnlyServerSideRequests: true } as any,
}))

vi.mock('src/ts/globalApi.svelte', () => ({
    forageStorage: { createAuth: async () => 'test-auth' },
}))
vi.mock('src/ts/storage/database.svelte', () => ({
    getDatabase: () => mocks.db,
}))

async function loadModule() {
    vi.resetModules()
    return await import('./pendingSends')
}

afterEach(() => {
    vi.unstubAllGlobals()
})

describe('pendingSends', () => {
    test('per-chat chain keeps register → clear in call order even when register is slow', async () => {
        const order: string[] = []
        let releaseRegister: () => void = () => {}
        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            const method = init?.method ?? 'GET'
            if (method === 'POST') {
                // Slow register: without the chain, the DELETE would overtake it.
                await new Promise<void>((r) => { releaseRegister = r })
                order.push('register')
            } else if (method === 'DELETE') {
                order.push('clear')
            }
            return new Response('{}', { status: 200 })
        }))
        const pending = await loadModule()

        pending.registerPendingSend('chat-1', 'gen-1')
        pending.clearPendingSend('chat-1')
        await new Promise((r) => setTimeout(r, 10))
        expect(order).toEqual([]) // clear queued behind the stalled register
        releaseRegister()
        await vi.waitFor(() => expect(order).toEqual(['register', 'clear']))
    })

    test('registration is toggle-gated; clearing is not', async () => {
        const calls: string[] = []
        vi.stubGlobal('fetch', vi.fn(async (_: RequestInfo | URL, init?: RequestInit) => {
            calls.push(init?.method ?? 'GET')
            return new Response('{}', { status: 200 })
        }))
        mocks.db = { nodeOnlyServerSideRequests: false }
        const pending = await loadModule()

        pending.registerPendingSend('chat-1', 'gen-1')
        pending.clearPendingSend('chat-1')
        await vi.waitFor(() => expect(calls).toEqual(['DELETE']))
    })

    test('claim returns true only on a confirmed server claim', async () => {
        vi.stubGlobal('fetch', vi.fn(async () => new Response('{"claimed":true}', { status: 200 })))
        const pending = await loadModule()
        expect(await pending.claimPendingSend('chat-1')).toBe(true)

        vi.stubGlobal('fetch', vi.fn(async () => new Response('{"claimed":false}', { status: 200 })))
        expect(await pending.claimPendingSend('chat-1')).toBe(false)

        vi.stubGlobal('fetch', vi.fn(async () => new Response('nope', { status: 404 }))) // older server
        expect(await pending.claimPendingSend('chat-1')).toBe(false)

        vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('down') }))
        expect(await pending.claimPendingSend('chat-1')).toBe(false)
    })

    test('takeResumable consumes exactly once; markResumable restores', async () => {
        vi.stubGlobal('fetch', vi.fn(async () => new Response('{}', { status: 200 })))
        const pending = await loadModule()
        pending.markResumable('chat-1', 'gen-1')
        expect(pending.takeResumable('chat-1')).toEqual({ generationId: 'gen-1' })
        expect(pending.takeResumable('chat-1')).toBeNull()
        pending.markResumable('chat-1')
        expect(get(pending.resumableSends).has('chat-1')).toBe(true)
    })
})

test('a superseded sender cannot clear or claim its replacement tombstone', async () => {
    mocks.db = { nodeOnlyServerSideRequests: true }
    const pending = await loadModule()
    let tombstone: string | null = null
    const fetch = vi.fn(async (input: string, init: RequestInit) => {
        const url = new URL(input, 'https://server.test')
        const body = init.body ? JSON.parse(String(init.body)) : {}
        if (url.pathname === '/api/pending-sends') {
            tombstone = body.generationId
        } else {
            const expected = init.method === 'DELETE' ? url.searchParams.get('generationId') : body.generationId
            const claimed = Boolean(tombstone && (!expected || expected === tombstone))
            if (claimed) tombstone = null
            return Response.json({ claimed })
        }
        return Response.json({})
    })
    vi.stubGlobal('fetch', fetch)
    pending.registerPendingSend('room', 'new')
    pending.markResumable('room', 'new')
    pending.clearPendingSend('room', 'old /1')
    expect(await pending.claimPendingSend('room', 'old /1')).toBe(false)
    expect(fetch.mock.calls[1][0]).toBe('/api/pending-sends/room?generationId=old%20%2F1')
    expect(JSON.parse(String(fetch.mock.calls[2][1].body))).toEqual({ generationId: 'old /1' })
    expect(tombstone).toBe('new')
    expect(pending.takeResumable('room')).toEqual({ generationId: 'new' })
    expect(await pending.claimPendingSend('room', 'new')).toBe(true)
    expect(tombstone).toBeNull()
})

test('carries ownerCharId and userMessageId across registration, claim, and resumable keying', async () => {
    mocks.db = { nodeOnlyServerSideRequests: true }
    const pending = await loadModule()
    let stored: any = null
    const fetchMock = vi.fn(async (input: string, init: RequestInit) => {
        const url = new URL(input, 'https://server.test')
        const body = init.body ? JSON.parse(String(init.body)) : {}
        if (url.pathname === '/api/pending-sends' && init.method === 'POST') {
            stored = body
            return Response.json({ success: true })
        }
        if (url.pathname.endsWith('/claim') && init.method === 'POST') {
            const matches = Boolean(
                stored
                && (!body.generationId || body.generationId === stored.generationId)
                && (!body.ownerCharId || !stored.ownerCharId || body.ownerCharId === stored.ownerCharId)
                && (!body.userMessageId || body.userMessageId === stored.userMessageId)
            )
            if (matches) stored = null
            return Response.json({ claimed: matches })
        }
        return Response.json({})
    })
    vi.stubGlobal('fetch', fetchMock)

    pending.registerPendingSend('dup', 'gA', 'A', 'uA')
    await vi.waitFor(() => expect(stored).toEqual({
        chatId: 'dup',
        generationId: 'gA',
        ownerCharId: 'A',
        userMessageId: 'uA',
    }))

    pending.markResumable('dup', 'gA', 'A', 'uA')
    expect(pending.hasResumable(get(pending.resumableSends), 'dup', 'A')).toBe(true)
    expect(pending.hasResumable(get(pending.resumableSends), 'dup', 'B')).toBe(false)
    expect(pending.takeResumable('dup', 'B')).toBeNull()

    expect(await pending.claimPendingSend('dup', 'gA', 'B', 'uA')).toBe(false)
    expect(await pending.claimPendingSend('dup', 'gA', 'A', 'uOld')).toBe(false)
    expect(stored).not.toBeNull()

    const taken = pending.takeResumable('dup', 'A')
    expect(taken).toEqual({ generationId: 'gA', ownerCharId: 'A', userMessageId: 'uA' })
    expect(await pending.claimPendingSend('dup', 'gA', 'A', 'uA')).toBe(true)
    expect(stored).toBeNull()
})

test('clearPendingSend scopes resumableSends to matching owner and listPendingSendsStrict distinguishes 404 vs 500 (#phase11)', async () => {
    mocks.db = { nodeOnlyServerSideRequests: true }
    const pending = await loadModule()
    const calls: { url: string; method: string }[] = []
    let mode: '404' | '500' | 'ok' = '404'
    vi.stubGlobal('fetch', vi.fn(async (input: string, init: RequestInit = {}) => {
        const url = String(input)
        calls.push({ url, method: init.method ?? 'GET' })
        if (url === '/api/pending-sends') {
            if (mode === '404') return new Response(null, { status: 404 })
            if (mode === '500') return new Response('err', { status: 500 })
            return Response.json({ pendingSends: [{ chatId: 'dup', generationId: 'gB', ownerCharId: 'B', userMessageId: 'uB', createdAt: 1000 }] })
        }
        return Response.json({ success: true })
    }))

    pending.markResumable('dup', 'gA', 'A', 'uA')
    pending.markResumable('dup', 'gB', 'B', 'uB')
    pending.clearPendingSend('dup', 'gA', 'A', 'uA')
    expect(pending.hasResumable(get(pending.resumableSends), 'dup', 'A')).toBe(false)
    expect(pending.hasResumable(get(pending.resumableSends), 'dup', 'B')).toBe(true)
    await vi.waitFor(() => {
        expect(calls).toContainEqual({ url: '/api/pending-sends/dup?generationId=gA&ownerCharId=A&userMessageId=uA', method: 'DELETE' })
    })

    expect(await pending.listPendingSendsStrict()).toEqual({ records: [], authoritative: false })
    mode = '500'
    await expect(pending.listPendingSendsStrict()).rejects.toThrow('500')
    mode = 'ok'
    expect(await pending.listPendingSendsStrict()).toEqual({
        records: [{ chatId: 'dup', generationId: 'gB', ownerCharId: 'B', userMessageId: 'uB', createdAt: 1000 }],
        authoritative: true,
    })
})

test('listPendingSendsStrict rejects malformed row shapes before cleanup (#phase12)', async () => {
    const pending = await loadModule()
    let payload: unknown = { pendingSends: [{ chatId: 'c1' }] }
    vi.stubGlobal('fetch', vi.fn(async () => Response.json(payload)))

    // Missing createdAt
    await expect(pending.listPendingSendsStrict()).rejects.toThrow('malformed')
    // Non-finite / string createdAt
    payload = { pendingSends: [{ chatId: 'c1', createdAt: '1000' }] }
    await expect(pending.listPendingSendsStrict()).rejects.toThrow('malformed')
    // Empty chatId
    payload = { pendingSends: [{ chatId: '', createdAt: 1000 }] }
    await expect(pending.listPendingSendsStrict()).rejects.toThrow('malformed')
    // Non-object element
    payload = { pendingSends: ['c1'] }
    await expect(pending.listPendingSendsStrict()).rejects.toThrow('malformed')
    // Bad optional ownerCharId type
    payload = { pendingSends: [{ chatId: 'c1', createdAt: 1000, ownerCharId: 42 }] }
    await expect(pending.listPendingSendsStrict()).rejects.toThrow('malformed')
})

test('markResumable and claimPendingSend preserve empty generationId and createdAt while isolating replacement banners (#phase14)', async () => {
    const pending = await loadModule()
    const claims: Array<{ url: string; body: any }> = []
    vi.stubGlobal('fetch', vi.fn(async (input: string, init?: RequestInit) => {
        claims.push({ url: String(input), body: init?.body ? JSON.parse(String(init.body)) : null })
        return Response.json({ claimed: true })
    }))

    pending.markResumable('c-leg', '', 'A', 'u1', 1000)
    // Clearing a different createdAt must NOT drop the stored entry.
    pending.clearPendingSend('c-leg', '', 'A', 'u1', 2000)
    expect(pending.hasResumable(get(pending.resumableSends), 'c-leg', 'A')).toBe(true)

    const taken = pending.takeResumable('c-leg', 'A')
    expect(taken).toEqual({ generationId: '', ownerCharId: 'A', userMessageId: 'u1', createdAt: 1000 })
    await expect(pending.claimPendingSend('c-leg', taken?.generationId ?? '', 'A', taken?.userMessageId, taken?.createdAt)).resolves.toBe(true)
    expect(claims[1]?.body).toEqual({
        generationId: '',
        ownerCharId: 'A',
        userMessageId: 'u1',
        createdAt: 1000,
    })

    vi.stubGlobal('fetch', vi.fn(async (input: string) => {
        if (input === '/api/pending-sends') {
            return Response.json({ pendingSends: [{ chatId: 'bad-neg', createdAt: -1 }] })
        }
        return Response.json({ claimed: false })
    }))
    await expect(pending.listPendingSendsStrict()).rejects.toThrow('malformed')

    vi.stubGlobal('fetch', vi.fn(async () =>
        Response.json({ pendingSends: [{ chatId: 'bad-frac', createdAt: 1.5 }] }),
    ))
    await expect(pending.listPendingSendsStrict()).rejects.toThrow('malformed')

    vi.stubGlobal('fetch', vi.fn(async () =>
        Response.json({ pendingSends: [{ chatId: 'bad-unsafe', createdAt: Number.MAX_SAFE_INTEGER + 1 }] }),
    ))
    await expect(pending.listPendingSendsStrict()).rejects.toThrow('malformed')
})
