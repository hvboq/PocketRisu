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

    test('stale generation cleanup keeps a newer recovery flag and uses a conditional server endpoint', async () => {
        const calls: [string, unknown][] = []
        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            calls.push([String(input), JSON.parse(String(init?.body))])
            return new Response('{}', { status: 200 })
        }))
        const pending = await loadModule()
        pending.markResumable('chat-1', 'gen-new')
        pending.clearPendingSend('chat-1', 'gen-old')
        expect(get(pending.resumableSends).get('chat-1')?.generationId).toBe('gen-new')
        await vi.waitFor(() => expect(calls).toEqual([['/api/pending-sends/chat-1/generations', { generationId: 'gen-old' }]]))
    })

    test('claim returns true only on a confirmed server claim', async () => {
        vi.stubGlobal('fetch', vi.fn(async () => new Response('{"claimed":true}', { status: 200 })))
        const pending = await loadModule()
        expect(await pending.claimPendingSend('chat-1', 'gen-1')).toBe(true)

        vi.stubGlobal('fetch', vi.fn(async () => new Response('{"claimed":false}', { status: 200 })))
        expect(await pending.claimPendingSend('chat-1', 'gen-1')).toBe(false)

        vi.stubGlobal('fetch', vi.fn(async () => new Response('nope', { status: 404 }))) // older server
        expect(await pending.claimPendingSend('chat-1', 'gen-1')).toBe(false)

        vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('down') }))
        expect(await pending.claimPendingSend('chat-1', 'gen-1')).toBe(false)
    })

    test('flags retain generation identity and stale discovery or restore cannot replace a newer flag', async () => {
        const pending = await loadModule()
        pending.markResumable('chat-1', 'gen-new', 200)
        pending.markResumable('chat-1', 'gen-old', 100)
        pending.restoreResumable('chat-1', { generationId: 'gen-old', createdAt: 100 })
        expect(pending.takeResumable('chat-1')).toEqual({ generationId: 'gen-new', createdAt: 200 })
        expect(pending.takeResumable('chat-1')).toBeNull()
        pending.restoreResumable('chat-1', { generationId: null })
        expect(pending.takeResumable('chat-1')?.generationId).toBeNull()
        pending.markResumable('chat-2', 'unknown-age')
        pending.markResumable('chat-2', 'unconfirmed-order', 300)
        expect(pending.takeResumable('chat-2')?.generationId).toBe('unknown-age')
    })

    test('claims send the discovered generation, including legacy null, without falling back on old servers', async () => {
        const fetchMock = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) => new Response('{}', { status: 404 }))
        vi.stubGlobal('fetch', fetchMock)
        const pending = await loadModule()
        expect(await pending.claimPendingSend('chat/1', null)).toBe(false)
        expect(fetchMock).toHaveBeenCalledTimes(1)
        expect(fetchMock.mock.calls[0][0]).toBe('/api/pending-sends/chat%2F1/generations/claim')
        expect(JSON.parse(String(fetchMock.mock.calls[0][1]?.body))).toEqual({ generationId: null })
    })
})
