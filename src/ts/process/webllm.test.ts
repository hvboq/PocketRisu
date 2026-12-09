import { beforeEach, expect, it, vi } from 'vitest'
import { CreateMLCEngine } from '@mlc-ai/web-llm'
import { chatCompletion, unloadEngine } from './webllm'

vi.mock('@mlc-ai/web-llm', () => ({ CreateMLCEngine: vi.fn() }))

const response = (content: string) => ({ choices: [{ message: { content } }] })
const loadEngine = vi.mocked(CreateMLCEngine)

function deferred<T>() {
    let resolve!: (value: T) => void
    const promise = new Promise<T>(complete => { resolve = complete })
    return { promise, resolve }
}

function makeEngine() {
    const create = vi.fn().mockResolvedValue(response('complete'))
    const engine = {
        chat: { completions: { create } },
        interruptGenerate: vi.fn().mockResolvedValue(undefined),
        unload: vi.fn().mockResolvedValue(undefined),
    }
    loadEngine.mockResolvedValueOnce(engine as unknown as Awaited<ReturnType<typeof CreateMLCEngine>>)
    return { engine, create }
}

beforeEach(async () => {
    await unloadEngine()
    loadEngine.mockReset()
})

it('interrupts active generation and reloads before the next request', async () => {
    const { engine, create } = makeEngine()
    const generated = deferred<ReturnType<typeof response>>()
    const started = deferred<void>()
    create.mockImplementationOnce(() => {
        started.resolve()
        return generated.promise
    })
    engine.interruptGenerate.mockImplementationOnce(async () => {
        generated.resolve(response('partial'))
    })
    const request = new AbortController()
    const cancelled = expect(chatCompletion([], 'qa-local', {}, request.signal)).rejects.toMatchObject({ name: 'AbortError' })

    await started.promise
    request.abort()
    await cancelled

    expect(engine.interruptGenerate).toHaveBeenCalledOnce()
    expect(engine.unload).toHaveBeenCalledOnce()
    makeEngine()
    await expect(chatCompletion([], 'qa-local', {})).resolves.toBe('complete')
    expect(loadEngine).toHaveBeenCalledTimes(2)
})

it('skips an aborted queued generation without interrupting the active request', async () => {
    const { engine, create } = makeEngine()
    const generated = deferred<ReturnType<typeof response>>()
    const started = deferred<void>()
    create.mockImplementationOnce(() => {
        started.resolve()
        return generated.promise
    })
    const active = chatCompletion([], 'qa-local', {})
    await started.promise
    const request = new AbortController()
    const queued = expect(chatCompletion([], 'qa-local', {}, request.signal)).rejects.toMatchObject({ name: 'AbortError' })

    request.abort()
    generated.resolve(response('active result'))
    await expect(active).resolves.toBe('active result')
    await queued

    expect(engine.interruptGenerate).not.toHaveBeenCalled()
    expect(create).toHaveBeenCalledOnce()
    expect(loadEngine).toHaveBeenCalledOnce()
})
