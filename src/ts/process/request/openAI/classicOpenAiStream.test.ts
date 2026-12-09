import { describe, expect, test } from 'vitest'
import { createClassicOpenAiStream } from './classicOpenAiStream'

const encoder = new TextEncoder()
const dataLine = (delta: object, index = 0) => 'data: ' + JSON.stringify({ choices: [{ index, delta }] })

async function collect(
    chunks: Uint8Array[],
    options?: Parameters<typeof createClassicOpenAiStream>[0],
    onClose?: () => void,
) {
    const body = new ReadableStream<Uint8Array>({
        pull(controller) {
            const chunk = chunks.shift()
            if (chunk) {
                controller.enqueue(chunk)
            } else {
                onClose?.()
                controller.close()
            }
        },
    })
    const reader = body.pipeThrough(createClassicOpenAiStream(options)).getReader()
    const snapshots = []
    while (true) {
        const { done, value } = await reader.read()
        if (done) return snapshots
        snapshots.push(value)
    }
}

describe('classic OpenAI stream', () => {
    test('reassembles split UTF-8 and CRLF lines, and reads an unterminated last line', async () => {
        const opening = encoder.encode(dataLine({ content: '안🙂' }) + '\r\n')
        const rest = encoder.encode('data: malformed\n' + dataLine({ content: '안🙂녕' }) + '\n'
            + 'data: {"choices":[{"index":0,"text":"!"}]}')
        const chunks = Array.from(opening, (byte) => Uint8Array.of(byte))
        const snapshots = await collect([...chunks, rest])

        expect(snapshots[chunks.length - 1]).toEqual({ '0': '안🙂' })
        expect(snapshots.at(-2)).toEqual({ '0': '안🙂녕' })
        expect(snapshots.at(-1)).toEqual({ '0': '안🙂녕!' })
    })

    test('ignores data after DONE and continues reading until upstream closes', async () => {
        let upstreamClosed = false
        const chunks = [dataLine({ content: 'Hello' }) + '\n', 'data: [DO', 'NE]\r\n', dataLine({ content: 'ignored' }) + '\n']
        const snapshots = await collect(chunks.map((chunk) => encoder.encode(chunk)), { textOnly: true }, () => { upstreamClosed = true })

        expect(upstreamClosed).toBe(true)
        expect(snapshots.at(-1)).toEqual({ '0': 'Hello' })
    })

    test('keeps each variant and tool call independently, and filters tools in text-only mode', async () => {
        const tool = (index: number, args: string, name?: string) => ({ index, function: { arguments: args, name } })
        const lines = [
            dataLine({ content: 'First', tool_calls: [tool(0, '{"a":', 'one'), tool(1, '{"b":', 'two')] }),
            dataLine({ content: 'Second', tool_calls: [tool(1, '2}'), tool(0, '{"a":1}')] }, 1),
        ]
        const chunks = lines.map((line) => encoder.encode(line + '\n'))
        const snapshots = await collect([...chunks], { multiGen: true })
        const last = snapshots.at(-1)!

        expect(last).toMatchObject({ '0': 'First', '1': 'Second' })
        expect(JSON.parse(last.__tool_calls)).toMatchObject({
            '0': { function: { name: 'one', arguments: '{"a":1}' } },
            '1': { function: { name: 'two', arguments: '{"b":2}' } },
        })
        expect((await collect(chunks, { textOnly: true })).at(-1)).toEqual({ '0': 'FirstSecond' })
    })

    test('projects reasoning and extracted JSON from the accumulated original content', async () => {
        const chunks = ['<think>why</thi', 'nk>yes', '!'].map((content) => encoder.encode(dataLine({ content }) + '\n'))
        const thinking = await collect(chunks, { deepSeekThinkingOutput: true })
        expect(thinking.map((snapshot) => snapshot['0'])).toEqual([
            '<think>why</thi',
            '<Thoughts>\nwhy\n</Thoughts>\nyes',
            '<Thoughts>\nwhy\n</Thoughts>\nyes!',
        ])

        const json = ['{"answer":', '"hello"}'].map((content) => encoder.encode(dataLine({ content }) + '\n'))
        const extracted = await collect(json, { extract: (text) => JSON.parse(text).answer })
        expect(extracted).toEqual([{ '0': 'hello' }])
    })
})
