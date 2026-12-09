import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { get } from 'svelte/store'
import { createHarness, gate, io, type StreamLane } from './test/sendChatHarness'
import { generationStates, notifyDatabaseRebased, requestStop, stopGeneration } from './generationState'
import { CharEmotion, selectedCharID } from '../stores.svelte'
import { pluginV2 } from '../plugins/plugins.svelte'
import { setDatabase } from '../storage/database.svelte'
import { getUnreadReply, unreadReplies } from '../status/replyActivity'
import type { OpenAIChat } from './index.svelte'
import { findPendingContinuation } from './continueMessage'

const platform = vi.hoisted(() => ({ nodeServer: false }))
vi.mock('../platform', async (importOriginal) => ({
    ...await importOriginal<typeof import('../platform')>(),
    get isNodeServer() { return platform.nodeServer },
}))

type Owner = 'a' | 'b'
let h: ReturnType<typeof createHarness>
beforeEach(() => {
    platform.nodeServer = false
    h = createHarness()
})
afterEach(async () => {
    try { await h.cleanup() }
    finally { vi.useRealTimers() }
})

const expectedSystem = {
    a: 'Character a|User a|a1-score|A-mode|null|faction-a|prior-a1\n\npersona-prompt-a\n\nembedded-lore-a\n\nlocal-lore-a1',
    b: 'Character b|User b|b1-score|B-mode|1|faction-b|prior-b1\n\npersona-prompt-b\n\nembedded-lore-b\n\nlocal-lore-b1',
}

function expectedMessages(id: Owner) {
    return [
        { role: 'system', content: expectedSystem[id] },
        { role: 'system', content: '[Start a new chat]' },
        { role: 'assistant', content: 'greeting-' + id },
        { role: 'assistant', content: 'prior-' + id + '1' },
        { role: 'user', content: 'question-' + id + '1' },
    ]
}

// Surface a send failure at the gate that it missed, including an early false return.
async function entered(lane: StreamLane, send: Promise<boolean>) {
    await Promise.race([lane.entered.reached, send.then(value => { throw Error('Send ended before provider admission: ' + value) })])
}

function startPair() {
    const a = h.send('a')
    const b = h.send('b')
    return { a, b, both: Promise.all([a, b]), entered: Promise.all([entered(h.lanes.a, a), entered(h.lanes.b, b)]) }
}

function output(id: Owner, generationId = h.lanes[id].request!.generationId) {
    return h.chat(id).message.find(m => m.chatId === generationId)
}

async function observe(id: Owner, expected: string) {
    if (vi.isFakeTimers()) {
        // Drive the provider's 50 ms coalescer, the 125 ms display flush and its animation frame.
        await vi.advanceTimersByTimeAsync(250)
        expect(output(id)?.data).toBe(expected)
    } else {
        await vi.waitFor(() => expect(output(id)?.data).toBe(expected), { interval: 10, timeout: 3000 })
    }
}

it('keeps the original reply metadata when continuation stops before the first response', async () => {
    const reply = {
        role: 'char' as const, chatId: 'original-reply', data: 'Original answer',
        generationInfo: { generationId: 'original-generation', model: 'Original model' },
        swipes: ['Other answer', 'Original answer'], swipeId: 1,
    }
    h.chat('a').message.push(structuredClone(reply))
    const sent = h.send('a', { continue: true })
    const lane = h.lanes.a
    await entered(lane, sent)
    stopGeneration('chat-a1', { runId: lane.request!.generationId })
    lane.finish()

    expect(await sent).toBe(false)
    expect(h.chat('a').message.at(-1)).toEqual(reply)
})

it.each(['off', 'balanced', 'strong'] as const)('keeps the existing reply when the %s stream only sends whitespace', async (mode) => {
    h.db.streamingDisplayOptimizationMode = mode
    const original = { role: 'char' as const, chatId: 'original-reply', data: 'Original ending',
        generationInfo: { generationId: 'original-generation' }, swipes: ['Other answer', 'Original ending'], swipeId: 1 }
    h.chat('a').message.push(structuredClone(original))
    const hook = vi.fn(async (text: string) => text + ' [processed again]')
    pluginV2.editoutput.add(hook)
    try {
        const sent = h.send('a', { continue: true })
        const lane = h.lanes.a
        await entered(lane, sent)
        lane.headers.open()
        lane.write('   ')
        lane.finish()

        expect(await sent).toBe(false)
        expect(hook).not.toHaveBeenCalled()
        expect(h.chat('a').message.at(-1)).toEqual(original)
    } finally {
        pluginV2.editoutput.delete(hook)
    }
})

it.each([200, 503])('keeps the empty continuation linked until its journal acknowledges the claim (%s)', async (claimStatus) => {
    h.db.nodeOnlyServerSideRequests = true
    h.db.modelPresets[0].useStreaming = false
    const original = { role: 'char' as const, chatId: 'original-reply', data: 'Original ending',
        generationInfo: { generationId: 'original-generation' },
        pendingContinuation: { generationId: 'discarded-generation', prefix: 'Original ending', discarded: true as const } }
    h.chat('a').message.push(structuredClone(original))
    const reply = () => h.chat('a').message.at(-1)!
    let claimGeneration: string | undefined

    vi.mocked(globalThis.fetch).mockImplementation(async input => {
        const url = String(input)
        if (url === '/api/model-jobs') return Response.json({ jobId: 'job-empty' })
        if (url === '/api/model-jobs/job-empty/stream') return Response.json({
            choices: [{ message: { role: 'assistant', content: '   ' } }],
        }, { headers: { 'x-model-job-upstream-status': '200' } })
        if (url === '/api/model-jobs/job-empty') return Response.json({ status: 'done' })
        if (url === '/api/model-jobs/job-empty/claim') {
            claimGeneration = reply().pendingContinuations?.find(link => link.generationId !== 'discarded-generation')?.generationId
            return new Response(null, { status: claimStatus })
        }
        if (url.startsWith('/api/pending-sends/')) return Response.json({})
        throw Error('Unexpected fetch ' + url)
    })

    expect(await h.send('a', { continue: true })).toBe(false)
    expect(reply().data).toBe(original.data)
    expect(claimGeneration).toBeDefined()
    expect(claimGeneration).not.toBe(original.generationInfo.generationId)
    expect(reply().generationInfo).toEqual(original.generationInfo)
    expect(findPendingContinuation(reply(), claimGeneration!)).toEqual(claimStatus === 200
        ? undefined : { generationId: claimGeneration, prefix: original.data })
    expect(findPendingContinuation(reply(), 'discarded-generation')).toEqual(original.pendingContinuation)
})

it.each([false, true])('does not overwrite a rebased reply during continuation (partial reply: %s)', async (partial) => {
    const original = { role: 'char' as const, chatId: 'original-reply', data: 'Original answer',
        generationInfo: { generationId: 'original-generation' }, swipes: ['Other answer', 'Original answer'], swipeId: 1 }
    h.chat('a').message.push(structuredClone(original))
    const lane = h.lanes.a
    const sent = h.send('a', { continue: true })
    await entered(lane, sent)
    if (partial) {
        lane.headers.open()
        lane.write(' and some text')
        await vi.waitFor(() => expect(h.chat('a').message.at(-1)?.data).toBe('Original answer and some text'))
    }

    const rebased = structuredClone(h.db)
    const reply = rebased.characters.find(char => char.chaId === 'char-a')!.chats
        .find(chat => chat.id === 'chat-a1')!.message.at(-1)!
    reply.data = 'Newer edit'
    reply.swipes![1] = reply.data
    setDatabase(rebased)
    notifyDatabaseRebased()

    lane.headers.open()
    lane.write(' from the old request')
    lane.finish()

    expect(await sent).toBe(false)
    expect(h.chat('a').message.at(-1)).toMatchObject({
        chatId: original.chatId, data: 'Newer edit', swipes: ['Other answer', 'Newer edit'],
    })
})

it('keeps endpoints, prompt inputs and output messages bound across selection changes, splices and a database rebase', async () => {
    const { a, b } = h.lanes
    for (const id of ['a', 'b'] as const) {
        h.char(id).triggerscript.push({ type: 'output', comment: 'record observed room', conditions: [],
            effect: [{ type: 'setvar', operator: '=', var: 'seen', value: '{{user}}|{{getvar::score}}|{{getglobalvar::toggle_mode}}' }] })
    }
    const sent = startPair()
    // Both calls have taken their snapshots and reached the first await.
    expect([...get(generationStates).keys()].sort()).toEqual(['chat-a1', 'chat-b1'])
    selectedCharID.set(2)
    h.db.globalChatVariables.toggle_mode = 'POISON'
    h.db.promptTemplate.splice(0, 1, { type: 'plain', role: 'system', type2: 'normal', text: 'POISON TEMPLATE' })
    await sent.entered
    for (const id of ['a', 'b'] as const) {
        const req = h.lanes[id].request!
        expect(req.url).toBe('https://provider.test/' + id + '/main')
        expect(req.method).toBe('POST')
        expect(req.body).toEqual({ model: 'wire-' + id, stream: true, max_tokens: id === 'a' ? 128 : 256,
            messages: expectedMessages(id) })
        expect(req.generationId).toBe(get(generationStates).get('chat-' + id + '1')!.generationId)
    }
    expect(a.request!.generationId).not.toBe(b.request!.generationId)
    a.headers.open()
    b.headers.open()
    b.write('B first')
    await observe('b', 'B first')
    a.write('A first')
    await observe('a', 'A first')

    // Move A, its room, and its output independently while the captured indexes still point elsewhere.
    const detachedA = h.chat('a')
    const idA = a.request!.generationId
    h.db.characters.unshift(...h.db.characters.splice(2, 1))
    h.char('a').chats.reverse()
    detachedA.message.unshift({ role: 'user', data: 'remote prefix', chatId: 'remote-1' })
    detachedA.message.push({ role: 'user', data: 'remote suffix', chatId: 'remote-2' })
    a.write('|after splice')
    await observe('a', 'A first|after splice')
    setDatabase(structuredClone(h.db))
    notifyDatabaseRebased()
    selectedCharID.set(h.db.characters.findIndex(char => char.chaId === 'char-b'))
    b.write('|done')
    b.finish()
    expect(await sent.b).toBe(true)
    expect(get(generationStates).has('chat-a1')).toBe(true)
    expect(io.trackChatForSave).not.toHaveBeenCalled()
    a.write('|done')
    a.finish()
    expect(await sent.both).toEqual([true, true])

    expect(detachedA.message.find(m => m.chatId === idA)?.data).toBe('A first|after splice')
    expect(h.chat('a').message.map(m => m.data)).toEqual([
        'remote prefix', 'prior-a1', 'question-a1', 'A first|after splice|done', 'remote suffix',
    ])
    expect(h.chat('b').message.map(m => m.data)).toEqual(['prior-b1', 'question-b1', 'B first|done'])
    for (const id of ['a', 'b'] as const) {
        const generationId = h.lanes[id].request!.generationId
        expect(output(id)).toMatchObject({ role: 'char', saying: 'char-' + id, chatId: generationId,
            generationInfo: { runId: generationId, generationId, model: 'Preset ' + id, modelId: 'wire-' + id,
                inputTokens: 10, outputTokens: id === 'a' ? 128 : 256, maxContext: id === 'a' ? 4096 : 8192,
                stageTiming: expect.any(Object) } })
        expect(h.chat(id).scriptstate.$seen).toBe('User ' + id + '|' + id + '1-score|' + id.toUpperCase() + '-mode')
        expect(h.chat(id, 2).scriptstate).toEqual({ $score: id + '2-score' })
        expect(output(id)?.promptInfo?.promptToggles).toEqual(id === 'a' ? [] : [{ key: 'Detail', value: 'ON' }])
        expect(h.chat(id, 2).message.map(m => m.data)).toEqual(['prior-' + id + '2', 'question-' + id + '2'])
        expect(h.chat(id).isStreaming).toBe(false)
    }
    expect(h.char('c').chats.map(chat => chat.message.map(m => m.data))).toEqual([['prior-c1', 'question-c1'], ['prior-c2', 'question-c2']])
    expect(io.trackChatForSave.mock.calls).toEqual([['char-a', 'chat-a1']])
    expect(io.requestImmediateSave).toHaveBeenCalledTimes(1)
})

it('rejects sibling-chat sends through both ordinary and indexed entry points during an overlap', async () => {
    const sent = startPair()
    await sent.entered
    const owner = get(generationStates).get('chat-a1')
    expect(await Promise.all([h.send('a'), h.send('a', {}, -1, 2), h.send('a', {}, 0, 2)])).toEqual([false, false, false])
    expect(get(generationStates).get('chat-a1')).toBe(owner)
    expect(get(generationStates).has('chat-a2')).toBe(false)
    expect(h.chat('a', 2).message.map(m => m.data)).toEqual(['prior-a2', 'question-a2'])
    expect(io.fetchNative).toHaveBeenCalledTimes(2)
    for (const id of ['a', 'b'] as const) { h.lanes[id].write(id); h.lanes[id].finish() }
    expect(await sent.both).toEqual([true, true])
})

it.each(['requestStop', 'stopGeneration'] as const)('%s force-releases only its run after eight seconds and fences a delayed output hook', async stopWith => {
    vi.useFakeTimers()
    const paused = gate()
    const resume = gate()
    const hook = async (text: string) => {
        if (text === 'stalled A') { paused.open(); await resume.reached }
        return text
    }
    pluginV2.editoutput.add(hook)
    try {
        const oldA = h.lanes.a
        const sent = startPair()
        await sent.entered
        oldA.headers.open()
        h.lanes.b.headers.open()
        oldA.write('stalled A')
        await paused.reached
        const oldId = oldA.request!.generationId
        const stop = { chatKey: 'chat-a1', runId: oldId }
        if (stopWith === 'requestStop') expect(requestStop(stop)).toBe('requested')
        else stopGeneration('chat-a1', { runId: oldId })
        expect(requestStop(stop)).toBe('alreadyStopping')
        expect(oldA.request!.signal.aborted).toBe(true)
        expect(h.lanes.b.request!.signal.aborted).toBe(false)
        await vi.advanceTimersByTimeAsync(7999)
        expect(get(generationStates).get('chat-a1')?.generationId).toBe(oldId)
        await vi.advanceTimersByTimeAsync(1)
        expect(get(generationStates).has('chat-a1')).toBe(false)
        const next = h.replaceLane('a')
        const nextSend = h.send('a')
        await entered(next, nextSend)
        next.headers.open()
        next.write('replacement')
        await observe('a', 'replacement')
        const nextOwner = get(generationStates).get('chat-a1')
        expect(nextOwner?.generationId).not.toBe(oldId)
        expect(requestStop(stop)).toBe('stale')
        const oldText = output('a', oldId)?.data
        resume.open()
        oldA.finish()
        expect(await sent.a).toBe(false)
        expect(get(generationStates).get('chat-a1')).toBe(nextOwner)
        expect(h.chat('a').isStreaming).toBe(true)
        expect(next.request!.signal.aborted).toBe(false)
        expect(output('a', oldId)?.data).toBe(oldText)
        expect(output('a')?.data).toBe('replacement')
        expect(io.trackChatForSave).not.toHaveBeenCalled()
        h.lanes.b.write('B survived')
        h.lanes.b.finish()
        next.write('|done')
        next.finish()
        expect(await Promise.all([nextSend, sent.b])).toEqual([true, true])
        expect(output('b')?.data).toBe('B survived')
        expect(output('a')?.data).toBe('replacement|done')
        expect(getUnreadReply(get(unreadReplies), { chaId: 'char-a', chatId: 'chat-a1' })?.runId).toBe(nextOwner?.runId)
    } finally {
        resume.open()
        pluginV2.editoutput.delete(hook)
    }
})

it.each(['preview', 'previewPrompt'] as const)('returns distinct per-invocation %s results during simultaneous previews', async kind => {
    const a: { body?: string, formated?: OpenAIChat[] } = { body: 'stale', formated: [] }
    const b: typeof a = {}
    const paused = gate()
    const resume = gate()
    const hold = async (text: string) => {
        if (text === 'question-a1') { paused.open(); await resume.reached }
        return text
    }
    pluginV2.editprocess.add(hold)
    try {
        const first = h.send('a', { [kind]: true, previewOut: a })
        const second = h.send('b', { [kind]: true, previewOut: b })
        expect(get(generationStates).size).toBe(2)
        selectedCharID.set(2)
        h.db.globalChatVariables.toggle_mode = 'POISON'
        await paused.reached
        expect(await second).toBe(true)
        expect(a).toEqual({})
        expect(Object.keys(b)).toEqual([kind === 'preview' ? 'formated' : 'body'])
        resume.open()
        expect(await first).toBe(true)
    } finally {
        resume.open()
        pluginV2.editprocess.delete(hold)
    }
    for (const [id, preview] of [['a', a], ['b', b]] as const) {
        if (kind === 'preview') {
            expect(preview.formated?.map(({ role, content }) => ({ role, content }))).toEqual(expectedMessages(id))
            expect(preview.body).toBeUndefined()
        } else {
            const request = JSON.parse(preview.body!)
            expect(request.url).toBe('https://provider.test/' + id + '/main')
            expect(request.body).toMatchObject({ model: 'wire-' + id, messages: expectedMessages(id) })
            expect(preview.formated).toBeUndefined()
        }
        expect(h.chat(id).message).toHaveLength(2)
    }
    expect(io.fetchNative).not.toHaveBeenCalled()
    expect(io.trackChatForSave).not.toHaveBeenCalled()
    expect(get(unreadReplies).size).toBe(0)
})

it('commits emotion selections against the latest store when two embedding calls finish out of order', async () => {
    const pending = { a: gate(), b: gate() }
    const scoring = { a: gate(), b: gate() }
    h.db.emotionProcesser = 'embedding'
    const history = (id: string): [string, string, number][] => Array.from({ length: 5 }, (_, n) => ['old', id, n])
    CharEmotion.set({ 'char-a': history('a'), 'char-b': history('b') })
    for (const id of ['a', 'b'] as const) {
        h.char(id).viewScreen = 'emotion'
        h.char(id).emotionImages = [['happy-' + id, 'image-' + id]]
    }
    io.scoreEmotion.mockImplementation(async (id: Owner) => {
        scoring[id].open()
        await pending[id].reached
        return [['emotion:happy-' + id, 1]]
    })
    try {
        const sent = startPair()
        await sent.entered
        for (const id of ['a', 'b'] as const) { h.lanes[id].write(id); h.lanes[id].finish() }
        await Promise.all([scoring.a.reached, scoring.b.reached])
        pending.b.open()
        expect(await sent.b).toBe(true)
        const completedB = get(CharEmotion)['char-b']
        expect(completedB).toEqual([...history('b').slice(1), ['happy-b', 'image-b', expect.any(Number)]])
        pending.a.open()
        expect(await sent.a).toBe(true)
        expect(get(CharEmotion)).toEqual({
            'char-a': [...history('a').slice(1), ['happy-a', 'image-a', expect.any(Number)]],
            'char-b': completedB,
        })
    } finally { pending.a.open(); pending.b.open() }
})

type DisplayMode = 'off' | 'balanced' | 'strong'
const modes: DisplayMode[] = ['off', 'balanced', 'strong']
const merges = ['aabb', 'abab', 'abba', 'baab', 'baba', 'bbaa']

function seededPlans() {
    const seed = Number(process.env.RISU_STRESS_SEED ?? 1729)
    const count = Number(process.env.RISU_STRESS_RUNS ?? 4)
    if (!Number.isSafeInteger(seed) || !Number.isSafeInteger(count) || count < 0) {
        throw Error('RISU_STRESS_SEED must be an integer and RISU_STRESS_RUNS a nonnegative integer')
    }
    let state = seed >>> 0
    const random = (n: number) => {
        state = (Math.imul(state, 1664525) + 1013904223) >>> 0
        return Math.floor((state / 0x100000000) * n)
    }
    return Array.from({ length: count }, (_, run) => {
        const remaining = { a: 3, b: 3 }
        let order = ''
        while (remaining.a + remaining.b > 0) {
            const id = random(remaining.a + remaining.b) < remaining.a ? 'a' : 'b'
            order += id
            remaining[id]--
        }
        return { seed, run, order, mode: modes[random(3)], selections: Array.from(order, () => random(3)) }
    })
}

// Each lane retains its own delta order. Wait for the real stream pump and display flush
// to acknowledge the next prefix before the scheduler releases another frame.
async function exerciseSchedule(order: string, mode: DisplayMode, selections: number[]) {
    vi.useFakeTimers()
    h.db.streamingDisplayOptimizationMode = mode
    const sent = startPair()
    await sent.entered
    const ids = ['a', 'b'] as const
    for (const id of ids) h.lanes[id].headers.open()
    const partial = { a: '', b: '' }
    for (let step = 0; step < order.length; step++) {
        const id = order[step] as Owner
        selectedCharID.set(selections[step])
        h.db.globalChatVariables.toggle_mode = 'mutation-' + step
        const token = id + step
        partial[id] += token
        h.lanes[id].write(token)
        await observe(id, partial[id])
        for (const owner of ids) {
            expect(get(generationStates).get('chat-' + owner + '1')?.generationId).toBe(h.lanes[owner].request!.generationId)
            expect(output(owner)?.data).toBe(partial[owner])
        }
        if (step === 1) {
            const room = h.chat(id)
            room.message.unshift({ role: 'user', data: 'inserted', chatId: 'inserted-' + id })
            h.char(id).chats.reverse()
        }
    }
    selectedCharID.set(2)
    const last = order.at(-1) as Owner
    const first = last === 'a' ? 'b' : 'a'
    h.lanes[first].finish()
    expect(await sent[first]).toBe(true)
    expect([...get(generationStates).keys()]).toEqual(['chat-' + last + '1'])
    h.lanes[last].finish()
    expect(await sent.both).toEqual([true, true])
    expect(io.trackChatForSave.mock.calls).toEqual([
        ['char-' + first, 'chat-' + first + '1'], ['char-' + last, 'chat-' + last + '1'],
    ])
    for (const id of ids) expect(output(id)?.data).toBe(partial[id])
}

const selectionOrders = [[0, 2, 1, 2], [1, 2, 0, 2]]
it.each(modes.flatMap(mode => merges.flatMap(order => selectionOrders.map(selections => ({ mode, order, selections })))))(
    'preserves cumulative replies and owners through $order with $mode display and selections $selections',
    async ({ mode, order, selections }) => { await exerciseSchedule(order, mode, selections) },
)

it.each(seededPlans())('seed $seed run $run streams $order with $mode display and selections $selections',
    async ({ order, mode, selections }) => { await exerciseSchedule(order, mode, selections) })

it.each([true, false])('keeps a direct reply and reports save confirmation %s separately', async (persisted) => {
    platform.nodeServer = true
    selectedCharID.set(h.db.characters.findIndex(char => char.chaId === 'char-a'))
    const saving = gate()
    const saved = gate()
    io.flushSaves.mockImplementationOnce(async () => {
        saving.open()
        await saved.reached
        return persisted
    })

    const onReplySaveFailed = vi.fn()
    const send = h.send('a', { onReplySaveFailed })
    await entered(h.lanes.a, send)
    h.lanes.a.headers.open()
    h.lanes.a.write('Final direct reply.')
    h.lanes.a.finish()

    const target = { chaId: 'char-a', chatId: 'chat-a1' }
    try {
        await Promise.race([saving.reached, send.then(() => { throw Error('Reply completed without an immediate save') })])
        expect(io.trackChatForSave.mock.calls).toEqual([[target.chaId, target.chatId]])
        expect(io.flushSaves).toHaveBeenCalledWith({ persistOnDisk: true })
        expect(output('a')?.data).toBe('Final direct reply.')
        expect(get(generationStates).has(target.chatId)).toBe(true)
        expect(getUnreadReply(get(unreadReplies), target)).toBeUndefined()
    } finally {
        saved.open()
    }

    expect(await send).toBe(true)
    expect(output('a')?.data).toBe('Final direct reply.')
    expect(onReplySaveFailed).toHaveBeenCalledTimes(persisted ? 0 : 1)
    expect(getUnreadReply(get(unreadReplies), target)?.messageId).toBe(persisted ? output('a')?.chatId : undefined)
})

it('runs beforeClaim before flushSaves and claim so reroll swipes and trailing comments are persisted first', async () => {
    h.db.nodeOnlyServerSideRequests = true
    h.db.modelPresets[0].useStreaming = false
    const observedAtFlush: { swipes?: string[], trailing?: string[] } = {}
    const observedAtClaim: { swipes?: string[], trailing?: string[] } = {}
    const savedSwipes = ['old-swipe-0', 'old-swipe-1']
    const trailing = { role: 'char' as const, data: 'trailing comment', isComment: true, chatId: 'comment-1' }

    io.flushSaves.mockImplementationOnce(async () => {
        const msgs = h.chat('a').message
        const reply = msgs.find(m => m.data === 'reroll reply')
        observedAtFlush.swipes = reply?.swipes ? [...reply.swipes] : undefined
        observedAtFlush.trailing = msgs.filter(m => m.isComment).map(m => m.data)
        return true
    })

    const fetchMock = vi.mocked(globalThis.fetch)
    fetchMock.mockImplementation(async (input, init) => {
        const url = String(input)
        if (url === '/api/pending-sends' && init?.method === 'POST') {
            return Response.json({})
        }
        if (url === '/api/model-jobs' && init?.method === 'POST') {
            return Response.json({ jobId: 'job-reroll' })
        }
        if (url === '/api/model-jobs/job-reroll/stream') {
            return new Response(JSON.stringify({ choices: [{ message: { role: 'assistant', content: 'reroll reply' } }] }), {
                status: 200,
                headers: {
                    'content-type': 'application/json',
                    'x-model-job-id': 'job-reroll',
                    'x-model-job-upstream-status': '200',
                },
            })
        }
        if (url === '/api/model-jobs/job-reroll' && (init?.method ?? 'GET') === 'GET') {
            return Response.json({ id: 'job-reroll', status: 'done' })
        }
        if (url === '/api/model-jobs/job-reroll/claim' && init?.method === 'POST') {
            const msgs = h.chat('a').message
            const reply = msgs.find(m => m.data === 'reroll reply')
            observedAtClaim.swipes = reply?.swipes ? [...reply.swipes] : undefined
            observedAtClaim.trailing = msgs.filter(m => m.isComment).map(m => m.data)
            return Response.json({ success: true })
        }
        if (init?.method === 'DELETE' && /^\/api\/pending-sends\/chat-a1\?generationId=/.test(url)) {
            return Response.json({})
        }
        throw Error('Unexpected fetch ' + url)
    })

    const ok = await h.send('a', {
        deferReplyReady: true,
        beforeClaim: ({ chat, runId }) => {
            const reply = chat.message.find(m => (m.generationInfo as { runId?: string })?.runId === runId && m.role === 'char')
            if (!reply) return false
            chat.message.push(trailing)
            reply.swipes = [...savedSwipes, reply.data]
            reply.swipeId = reply.swipes.length - 1
            return true
        },
    })

    expect(ok).toBe(true)
    expect(observedAtFlush).toEqual({ swipes: ['old-swipe-0', 'old-swipe-1', 'reroll reply'], trailing: ['trailing comment'] })
    expect(observedAtClaim).toEqual({ swipes: ['old-swipe-0', 'old-swipe-1', 'reroll reply'], trailing: ['trailing comment'] })
})


