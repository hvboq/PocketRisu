import { afterEach, describe, expect, test, vi } from 'vitest'
import { SandboxHost } from './factory'

// collectTransferables() checks `instanceof ImageBitmap`, which happy-dom lacks.
if (typeof ImageBitmap === 'undefined') vi.stubGlobal('ImageBitmap', class {})

// A host whose iframe is a stub: callbacks from the plugin come back as
// wrappers that post INVOKE_CALLBACK and wait for CALLBACK_RETURN, which a
// stub never sends — the state of a plugin that was unloaded mid-call.
function hostWithCallback() {
    const host = new SandboxHost({})
    const postMessage = vi.fn()
    ;(host as any).iframe = { contentWindow: { postMessage }, remove: vi.fn() }
    const [callback] = (host as any).deserializeArgs([{ __type: 'CALLBACK_REF', id: 'cb1' }])
    return { host, callback: callback as (...args: any[]) => Promise<unknown>, postMessage }
}

const unhandled: unknown[] = []
const onUnhandled = (reason: unknown) => { unhandled.push(reason) }

afterEach(() => {
    process.off('unhandledRejection', onUnhandled)
    unhandled.length = 0
})

describe('SandboxHost.terminate', () => {
    test('rejects a callback still waiting on the iframe', async () => {
        const { host, callback, postMessage } = hostWithCallback()
        const call = callback('x')
        expect(postMessage).toHaveBeenCalledTimes(1)

        host.terminate()

        await expect(call).rejects.toThrow('Sandbox terminated')
    })

    test('fails a callback called after termination without posting it', async () => {
        const { host, callback, postMessage } = hostWithCallback()
        host.terminate()

        await expect(callback('x')).rejects.toThrow('Sandbox terminated')
        expect(postMessage).not.toHaveBeenCalled()
    })

    test('a call nobody awaits does not become an unhandled rejection', async () => {
        process.on('unhandledRejection', onUnhandled)
        const { host, callback } = hostWithCallback()

        callback('pending at terminate')
        host.terminate()
        callback('after terminate')
        await new Promise((r) => setTimeout(r, 10))

        expect(unhandled).toEqual([])
    })
})

describe('SandboxHost security hardening', () => {
    function setupHost(apiFactory: Record<string, any>, userCode = '') {
        const host = new SandboxHost(apiFactory)
        const postMessage = vi.fn()
        const iframe = document.createElement('iframe')
        Object.defineProperty(iframe, 'contentWindow', {
            value: { postMessage },
            configurable: true,
        })
        const stop = host.run(iframe, userCode)
        return { host, iframe, postMessage, stop }
    }

    test('run() escapes </script tags inside userCode', () => {
        const { iframe, stop } = setupHost({}, 'console.log("</script><img src=x>")')
        try {
            expect(iframe.srcdoc).toContain('<\\/script><img src=x>')
            expect(iframe.srcdoc.match(/<\/script>/gi)).toHaveLength(1)
        } finally {
            stop()
        }
    })

    test('CALL_ROOT allows own methods and rejects inherited Object.prototype methods', async () => {
        const { host, iframe, postMessage, stop } = setupHost({ ping: () => 'pong' })
        try {
            const handler = (host as any).messageHandlerRef as (ev: any) => Promise<void>
            await handler({
                source: iframe.contentWindow,
                data: { type: 'CALL_ROOT', reqId: 'r-ok', method: 'ping', args: [] },
            })
            expect(postMessage).toHaveBeenLastCalledWith(
                expect.objectContaining({ type: 'RESPONSE', reqId: 'r-ok', result: 'pong' }),
                '*',
                [],
            )

            for (const method of ['toString', 'constructor']) {
                await handler({
                    source: iframe.contentWindow,
                    data: { type: 'CALL_ROOT', reqId: `r-${method}`, method, args: [] },
                })
                expect(postMessage).toHaveBeenLastCalledWith(
                    expect.objectContaining({
                        type: 'RESPONSE',
                        reqId: `r-${method}`,
                        error: expect.stringMatching(/not found/),
                    }),
                    '*',
                    [],
                )
            }
        } finally {
            stop()
        }
    })

    test('CALL_INSTANCE allows class prototype methods and blocks Object.prototype / meta properties', async () => {
        class Greeter {
            greet() {
                return 'hi'
            }
        }
        const { host, iframe, postMessage, stop } = setupHost({})
        try {
            ;(host as any).instanceRegistry.set('inst-1', new Greeter())
            const handler = (host as any).messageHandlerRef as (ev: any) => Promise<void>

            await handler({
                source: iframe.contentWindow,
                data: { type: 'CALL_INSTANCE', id: 'inst-1', reqId: 'i-ok', method: 'greet', args: [] },
            })
            expect(postMessage).toHaveBeenLastCalledWith(
                expect.objectContaining({ type: 'RESPONSE', reqId: 'i-ok', result: 'hi' }),
                '*',
                [],
            )

            for (const method of ['constructor', '__proto__', 'prototype', 'toString']) {
                await handler({
                    source: iframe.contentWindow,
                    data: { type: 'CALL_INSTANCE', id: 'inst-1', reqId: `i-${method}`, method, args: [] },
                })
                expect(postMessage).toHaveBeenLastCalledWith(
                    expect.objectContaining({
                        type: 'RESPONSE',
                        reqId: `i-${method}`,
                        error: expect.stringMatching(/is blocked/),
                    }),
                    '*',
                    [],
                )
            }
        } finally {
            stop()
        }
    })
})
