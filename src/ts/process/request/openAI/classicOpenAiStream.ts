import type { StreamResponseChunk } from '../request'

export const CLASSIC_OPENAI_JOB_ADAPTER = 'classic-openai'

interface ClassicOpenAiStreamOptions {
    multiGen?: boolean
    textOnly?: boolean
    deepSeekThinkingOutput?: boolean
    extract?: (text: string) => string
}

function appendFragment(current: string, incoming: string): string {
    if (incoming.length > current.length && incoming.startsWith(current)) return incoming
    return current + incoming
}

export function createClassicOpenAiStream(options: ClassicOpenAiStreamOptions = {}): TransformStream<Uint8Array, StreamResponseChunk> {
    const decoder = new TextDecoder()
    const response: StreamResponseChunk = {}
    const toolCalls: Record<number, {
        id: string | null
        type: 'function'
        function: { name: string | null; arguments: string }
    }> = Object.create(null)
    let pending = ''
    let reasoning = ''
    let completed = false

    function readLine(line: string) {
        if (completed || !line.startsWith('data: ')) return
        const data = line.slice(6).trimEnd()
        if (data === '[DONE]') {
            completed = true
            return
        }
        try {
            for (const choice of JSON.parse(data).choices) {
                const text = choice.delta?.content ?? choice.text
                if (text) {
                    const index = options.multiGen ? String(choice.index) : '0'
                    response[index] = appendFragment(response[index] ?? '', text)
                }
                if (!options.textOnly && choice.delta?.tool_calls) {
                    for (const call of choice.delta.tool_calls) {
                        const entry = toolCalls[call.index ?? 0] ??= {
                            id: null,
                            type: 'function',
                            function: { name: null, arguments: '' },
                        }
                        if (call.id) entry.id = call.id
                        if (call.function?.name) entry.function.name = call.function.name
                        if (call.function?.arguments) {
                            entry.function.arguments = appendFragment(entry.function.arguments, call.function.arguments)
                        }
                    }
                    response.__tool_calls = JSON.stringify(toolCalls)
                }
                const thinking = choice.delta?.reasoning_content ?? choice.delta?.reasoning
                if (thinking) reasoning = appendFragment(reasoning, thinking)
            }
        } catch {
            // Some compatible providers send non-JSON lines between valid events.
        }
    }

    function emit(controller: TransformStreamDefaultController<StreamResponseChunk>) {
        const snapshot = { ...response }
        let thinking = reasoning
        if (options.deepSeekThinkingOutput && snapshot['0'] !== undefined) {
            snapshot['0'] = snapshot['0'].replace(/(.*)<\/think>/gms, (_, prefix) => {
                thinking = prefix
                return ''
            })
            thinking = thinking.replace(/<think>/gm, '')
        }
        const extract = options.extract
        if (extract) {
            try {
                controller.enqueue(Object.fromEntries(
                    Object.entries(snapshot).map(([key, value]) => [key, extract(value)]),
                ))
            } catch {
                // The accumulated content may not yet be valid JSON.
            }
        } else if (thinking) {
            controller.enqueue({ '0': '<Thoughts>\n' + thinking + '\n</Thoughts>\n' + (snapshot['0'] ?? '') })
        } else if (options.textOnly) {
            controller.enqueue({ '0': snapshot['0'] ?? '' })
        } else {
            controller.enqueue(snapshot)
        }
    }

    return new TransformStream<Uint8Array, StreamResponseChunk>({
        transform(chunk, controller) {
            // Keep draining after [DONE] so the job transport observes the upstream close.
            if (completed) return
            const [first, ...lines] = decoder.decode(chunk, { stream: true }).split('\n')
            pending += first
            for (const line of lines) {
                readLine(pending)
                pending = line
            }
            emit(controller)
        },
        flush(controller) {
            if (!completed && pending) {
                readLine(pending + decoder.decode())
                emit(controller)
            }
        },
    })
}
