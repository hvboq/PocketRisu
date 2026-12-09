import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { get } from 'svelte/store'
import {
    abortGeneration,
    acquireCharacterMaintenance,
    beginPreparingSend,
    getPreparingSend,
    releaseCharacterMaintenance,
    releasePreparingSend,
    requestStop,
    chatGenKey,
    chatProcessStage,
    doingChat,
    endAllGenerations,
    endGeneration,
    generatingCharIds,
    generationStates,
    getCharacterGeneration,
    getGenerationStage,
    isAnyGenerating,
    isCharacterGenerating,
    isChatGenerating,
    markStopFailed,
    registerAbort,
    registerActiveChatKeyResolver,
    setGenerationStage,
    startGeneration,
    stopGeneration,
    syncDoingChat,
} from './generationState'

beforeEach(() => {
    // endAllGenerations preserves background entries by design; drop them too.
    generationStates.set(new Map())
    endAllGenerations()
    chatProcessStage.set(0)
    registerActiveChatKeyResolver(null)
})

describe('chatGenKey', () => {
    it('uses the real chat id when present', () => {
        expect(chatGenKey('chat-1')).toBe('chat-1')
    })
    it('falls back to a shared key for id-less chats', () => {
        expect(chatGenKey(undefined)).toBe(chatGenKey(undefined))
    })
})

describe('map lifecycle', () => {
    it('start/end creates and removes the entry', () => {
        startGeneration('c1', 'g1')
        expect(isChatGenerating('c1')).toBe(true)
        expect(get(generationStates).get('c1')?.generationId).toBe('g1')
        endGeneration('c1')
        expect(isChatGenerating('c1')).toBe(false)
        expect(get(generationStates).size).toBe(0)
    })

    it('isChatGenerating is per chat', () => {
        startGeneration('c1', 'g1')
        expect(isChatGenerating('c1')).toBe(true)
        expect(isChatGenerating('c2')).toBe(false)
        startGeneration('c2', 'g2')
        endGeneration('c1')
        expect(isChatGenerating('c1')).toBe(false)
        expect(isChatGenerating('c2')).toBe(true)
    })

    it('endGeneration on an unknown chat is a no-op', () => {
        startGeneration('c1', 'g1')
        endGeneration('other')
        expect(isChatGenerating('c1')).toBe(true)
    })

    it('endAllGenerations clears everything live', () => {
        startGeneration('c1', 'g1')
        startGeneration('c2', 'g2')
        endAllGenerations()
        expect(get(generationStates).size).toBe(0)
        expect(get(doingChat)).toBe(false)
    })

    it('endAllGenerations preserves background entries (running server-side jobs)', () => {
        startGeneration('c1', 'g1')
        startGeneration('bg', 'g-bg', 'background')
        endAllGenerations()
        expect(isChatGenerating('c1')).toBe(false)
        expect(isChatGenerating('bg')).toBe(true)
        expect(get(generationStates).get('bg')?.kind).toBe('background')
    })
})

describe('background kind', () => {
    it('does not flip the global doingChat', () => {
        startGeneration('bg', 'g1', 'background')
        expect(get(doingChat)).toBe(false)
        expect(isChatGenerating('bg')).toBe(true) // per-chat guard still held
        startGeneration('live', 'g2')
        expect(get(doingChat)).toBe(true)
        endGeneration('live')
        // background alone → global stays false
        expect(get(doingChat)).toBe(false)
        expect(isChatGenerating('bg')).toBe(true)
    })
})

describe('doingChat compat sync', () => {
    it('mirrors map emptiness through the lifecycle', () => {
        expect(get(doingChat)).toBe(false)
        startGeneration('c1', 'g1')
        expect(get(doingChat)).toBe(true)
        startGeneration('c2', 'g2')
        endGeneration('c1')
        // another chat still generating → stays true
        expect(get(doingChat)).toBe(true)
        endGeneration('c2')
        expect(get(doingChat)).toBe(false)
    })

    it('isAnyGenerating derives from the map', () => {
        expect(get(isAnyGenerating)).toBe(false)
        startGeneration('c1', 'g1')
        expect(get(isAnyGenerating)).toBe(true)
        endGeneration('c1')
        expect(get(isAnyGenerating)).toBe(false)
    })
})

describe('setGenerationStage', () => {
    it('feeds the global compat store (last write wins)', () => {
        setGenerationStage('c1', 3)
        setGenerationStage('c2', 1)
        expect(get(chatProcessStage)).toBe(1)
    })
})

describe('abort registry', () => {
    it('adopts a pre-registered controller into the generation and aborts it', () => {
        const controller = new AbortController()
        registerAbort('c1', controller)
        startGeneration('c1', 'g1')
        expect(get(generationStates).get('c1')?.abortController).toBe(controller)
        expect(abortGeneration('c1')).toBe(true)
        expect(controller.signal.aborted).toBe(true)
    })

    it('attaches to a live generation when the entry already exists', () => {
        startGeneration('c1', 'g1')
        const controller = new AbortController()
        registerAbort('c1', controller)
        abortGeneration('c1')
        expect(controller.signal.aborted).toBe(true)
    })

    it('aborts a still-pending controller (abort clicked before registration)', () => {
        const controller = new AbortController()
        registerAbort('c1', controller)
        expect(abortGeneration('c1')).toBe(true)
        expect(controller.signal.aborted).toBe(true)
    })

    it('only aborts the targeted chat', () => {
        const c1 = new AbortController()
        const c2 = new AbortController()
        registerAbort('c1', c1)
        registerAbort('c2', c2)
        startGeneration('c1', 'g1')
        startGeneration('c2', 'g2')
        abortGeneration('c1')
        expect(c1.signal.aborted).toBe(true)
        expect(c2.signal.aborted).toBe(false)
    })

    it('returns false when there is nothing to abort', () => {
        expect(abortGeneration('c1')).toBe(false)
        startGeneration('c1', 'g1') // no controller registered
        expect(abortGeneration('c1')).toBe(false)
    })

    it('the controller survives a keepPendingAbort end/restart under the same key (auto-continue)', () => {
        const controller = new AbortController()
        registerAbort('c1', controller)
        startGeneration('c1', 'g1')
        endGeneration('c1', { keepPendingAbort: true })
        startGeneration('c1', 'g2')
        expect(get(generationStates).get('c1')?.abortController).toBe(controller)
        expect(abortGeneration('c1')).toBe(true)
        expect(controller.signal.aborted).toBe(true)
    })

    it('a terminal endGeneration drops the pending controller (no stale adoption)', () => {
        const controller = new AbortController()
        registerAbort('c1', controller)
        startGeneration('c1', 'g1')
        endGeneration('c1')
        startGeneration('c1', 'g2')
        expect(get(generationStates).get('c1')?.abortController).toBeUndefined()
        expect(abortGeneration('c1')).toBe(false)
        expect(controller.signal.aborted).toBe(false)
    })

    it('reports false when the wired controller was already aborted', () => {
        const controller = new AbortController()
        registerAbort('c1', controller)
        startGeneration('c1', 'g1')
        expect(abortGeneration('c1')).toBe(true)
        expect(abortGeneration('c1')).toBe(false)
    })

    it('endAllGenerations clears pending controllers', () => {
        registerAbort('c1', new AbortController())
        endAllGenerations()
        expect(abortGeneration('c1')).toBe(false)
    })
})

describe('syncDoingChat', () => {
    it('re-converges the compat store with the map after an external pulse', () => {
        doingChat.set(true) // Suggestion.svelte pulse
        syncDoingChat()
        expect(get(doingChat)).toBe(false)
        startGeneration('c1', 'g1')
        doingChat.set(false)
        syncDoingChat()
        expect(get(doingChat)).toBe(true)
    })
})

describe('owner-scoped endGeneration', () => {
    it('ignores an end from a generation that no longer owns the key', () => {
        startGeneration('c1', 'new')
        expect(endGeneration('c1', { generationId: 'old' })).toBe(false)
        expect(isChatGenerating('c1')).toBe(true)
        expect(endGeneration('c1', { generationId: 'new' })).toBe(true)
        expect(isChatGenerating('c1')).toBe(false)
    })

    it('ignores an end from a caller whose controller is not the registered one', () => {
        const oldCtl = new AbortController()
        const newCtl = new AbortController()
        registerAbort('c1', newCtl)
        startGeneration('c1', 'g-new')
        expect(endGeneration('c1', { controller: oldCtl })).toBe(false)
        expect(isChatGenerating('c1')).toBe(true)
        expect(endGeneration('c1', { controller: newCtl })).toBe(true)
        expect(isChatGenerating('c1')).toBe(false)
    })

    it('does not drop a newer pending controller registered before its generation starts', () => {
        const oldCtl = new AbortController()
        const newCtl = new AbortController()
        registerAbort('c1', newCtl)
        expect(endGeneration('c1', { controller: oldCtl })).toBe(false)
        startGeneration('c1', 'g-new')
        expect(get(generationStates).get('c1')?.abortController).toBe(newCtl)
    })

    it('an owner end after the entry is gone still reports success', () => {
        const ctl = new AbortController()
        expect(endGeneration('c1', { controller: ctl })).toBe(true)
    })
})

describe('stopGeneration (#85)', () => {
    beforeEach(() => { vi.useFakeTimers() })
    afterEach(() => { vi.useRealTimers() })

    it('aborts and leaves release to the pipeline when it winds down in time', () => {
        const ctl = new AbortController()
        registerAbort('c1', ctl)
        startGeneration('c1', 'g1')
        const released = vi.fn()
        stopGeneration('c1', { graceMs: 1000, onForceReleased: released })
        expect(ctl.signal.aborted).toBe(true)
        endGeneration('c1', { generationId: 'g1' })
        vi.advanceTimersByTime(1000)
        expect(released).not.toHaveBeenCalled()
    })

    it('force-releases a live generation that ignores the abort', () => {
        const ctl = new AbortController()
        registerAbort('c1', ctl)
        startGeneration('c1', 'g1')
        const released = vi.fn()
        stopGeneration('c1', { graceMs: 1000, onForceReleased: released })
        vi.advanceTimersByTime(999)
        expect(get(doingChat)).toBe(true)
        vi.advanceTimersByTime(1)
        expect(isChatGenerating('c1')).toBe(false)
        expect(get(doingChat)).toBe(false)
        expect(released).toHaveBeenCalledWith('c1')
    })

    it('does not release a newer generation that took the key during the grace period', () => {
        startGeneration('c1', 'g1')
        const released = vi.fn()
        stopGeneration('c1', { graceMs: 1000, onForceReleased: released })
        endGeneration('c1', { generationId: 'g1' })
        startGeneration('c1', 'g2')
        vi.advanceTimersByTime(1000)
        expect(get(generationStates).get('c1')?.generationId).toBe('g2')
        expect(released).not.toHaveBeenCalled()
    })

    it('leaves background (server job) entries to their poll loop', () => {
        startGeneration('c1', 'job', 'background')
        const released = vi.fn()
        stopGeneration('c1', { graceMs: 1000, onForceReleased: released })
        vi.advanceTimersByTime(1000)
        expect(isChatGenerating('c1')).toBe(true)
        expect(released).not.toHaveBeenCalled()
    })

    it('a force-released send waking up later cannot end the next send', () => {
        const oldCtl = new AbortController()
        registerAbort('c1', oldCtl)
        startGeneration('c1', 'g1')
        stopGeneration('c1', { graceMs: 1000 })
        vi.advanceTimersByTime(1000)
        const newCtl = new AbortController()
        registerAbort('c1', newCtl)
        startGeneration('c1', 'g2')
        // The stuck pipeline finally returns and runs both of its ends.
        expect(endGeneration('c1', { generationId: 'g1' })).toBe(false)
        expect(endGeneration('c1', { controller: oldCtl })).toBe(false)
        expect(get(generationStates).get('c1')?.generationId).toBe('g2')
    })
})

describe('multi-character concurrency & per-chat stages', () => {
    it('tracks per-character active state and fallback chat keys', () => {
        startGeneration('chat-a1', 'gen-a1', 'live', 'char-a')
        startGeneration('chat-b1', 'gen-b1', 'live', 'char-b')

        expect(isCharacterGenerating('char-a')).toBe(true)
        expect(isCharacterGenerating('char-b')).toBe(true)
        expect(isCharacterGenerating('char-c')).toBe(false)
        expect(getCharacterGeneration('char-a')?.[0]).toBe('chat-a1')
        expect(getCharacterGeneration('char-b')?.[1].generationId).toBe('gen-b1')

        // Fallback matching via chat key list when charId was omitted on an older entry
        startGeneration('chat-c2', 'gen-c2', 'live')
        expect(isCharacterGenerating('char-c', ['chat-c1', 'chat-c2'])).toBe(true)

        const activeChars = get(generatingCharIds)
        expect(activeChars.has('char-a')).toBe(true)
        expect(activeChars.has('char-b')).toBe(true)
    })

    it('isolates generation stages across concurrent characters', () => {
        startGeneration('chat-a1', 'gen-a1', 'live', 'char-a')
        startGeneration('chat-b1', 'gen-b1', 'live', 'char-b')

        setGenerationStage('chat-a1', 3)
        setGenerationStage('chat-b1', 1)

        expect(getGenerationStage('chat-a1')).toBe(3)
        expect(getGenerationStage('chat-b1')).toBe(1)
        expect(getGenerationStage('unknown')).toBe(0)
    })

    it('keeps remaining character generating and doingChat true when one ends', () => {
        const ctlA = new AbortController()
        const ctlB = new AbortController()
        registerAbort('chat-a1', ctlA)
        registerAbort('chat-b1', ctlB)
        startGeneration('chat-a1', 'gen-a1', 'live', 'char-a')
        startGeneration('chat-b1', 'gen-b1', 'live', 'char-b')

        expect(get(doingChat)).toBe(true)
        abortGeneration('chat-a1')
        expect(ctlA.signal.aborted).toBe(true)
        expect(ctlB.signal.aborted).toBe(false)

        endGeneration('chat-a1', { generationId: 'gen-a1' })
        expect(isCharacterGenerating('char-a')).toBe(false)
        expect(isCharacterGenerating('char-b')).toBe(true)
        expect(get(generatingCharIds).has('char-a')).toBe(false)
        expect(get(generatingCharIds).has('char-b')).toBe(true)
        expect(get(doingChat)).toBe(true)

        endGeneration('chat-b1', { generationId: 'gen-b1' })
        expect(isCharacterGenerating('char-b')).toBe(false)
        expect(get(doingChat)).toBe(false)
    })

    it('avoids cross-character collisions on nochat and strict charId entries', () => {
        startGeneration('nochat', 'gen-a', 'live', 'char-a')
        expect(isCharacterGenerating('char-b', ['nochat'])).toBe(false)
        expect(isCharacterGenerating('char-a', ['nochat'])).toBe(true)

        startGeneration('nochat', 'gen-anon', 'live')
        expect(isCharacterGenerating('char-b', ['nochat'])).toBe(false)

        startGeneration('chat-b-1', 'gen-b', 'live')
        expect(isCharacterGenerating('char-b', ['chat-b-1'])).toBe(true)
    })
})

describe('owner-scoped admission and stopping', () => {
    it('reports unavailable, stale, requested, and alreadyStopping for the specified run and wire attempt', () => {
        vi.useFakeTimers()
        try {
            const controller = new AbortController()
            const stop = (runId: string, generationId: string) => requestStop({ chatKey: 'room', runId, generationId })
            expect(stop('run', 'leg')).toBe('unavailable')
            registerAbort('room', controller)
            startGeneration('room', 'leg', 'live', 'char-a', 'run')
            expect(stop('old-run', 'leg')).toBe('stale')
            expect(stop('run', 'old-leg')).toBe('stale')
            expect(controller.signal.aborted).toBe(false)
            expect(stop('run', 'leg')).toBe('requested')
            expect(controller.signal.aborted).toBe(true)
            expect(stop('run', 'leg')).toBe('alreadyStopping')
        } finally { vi.useRealTimers() }
    })

    it('accepts stage updates only from the current attempt', () => {
        startGeneration('room', 'first')
        setGenerationStage('room', 3, 'first')
        startGeneration('room', 'replacement')
        setGenerationStage('room', 2, 'replacement')
        setGenerationStage('room', 4, 'first')
        expect(getGenerationStage('room')).toBe(2)
    })

    it('holds a preparation token until its owner releases or stops it', () => {
        const first = beginPreparingSend('char-a', 'a1')!
        try {
            expect(getPreparingSend('char-a')).toBe(first)
            expect(beginPreparingSend('char-a', 'a2')).toBeNull()
            expect(acquireCharacterMaintenance('char-a')).toBe(false)
            expect(requestStop({ chatKey: 'a1', runId: 'stale' })).toBe('stale')
            expect(requestStop({ chatKey: 'a1', runId: first.runId })).toBe('requested')
            expect(first.controller.signal.aborted).toBe(true)
            const second = beginPreparingSend('char-a', 'a2')!
            releasePreparingSend(first)
            expect(getPreparingSend('char-a')).toBe(second)
            releasePreparingSend(second)
            expect(getPreparingSend('char-a')).toBeUndefined()
        } finally { releasePreparingSend(getPreparingSend('char-a')!) }
    })

    it('maintenance excludes preparations and generations for its own character', () => {
        startGeneration('a1', 'wire', 'background')
        expect(acquireCharacterMaintenance('char-a', ['a1', 'a2'])).toBe(false)
        endGeneration('a1')
        expect(acquireCharacterMaintenance('char-a')).toBe(true)
        try {
            expect(acquireCharacterMaintenance('char-a')).toBe(false)
            expect(beginPreparingSend('char-a', 'a2')).toBeNull()
            const other = beginPreparingSend('char-b', 'b1')
            expect(other?.chatId).toBe('b1')
            releasePreparingSend(other!)
        } finally { releaseCharacterMaintenance('char-a') }
        expect(acquireCharacterMaintenance('char-a')).toBe(true)
        releaseCharacterMaintenance('char-a')
    })
})

describe('foreground-scoped chatProcessStage & stopFailedAt retry-stop', () => {
    it('prevents background character stage updates from clobbering global chatProcessStage when multiple chats are active', () => {
        let activeChatKey: string | undefined = 'chat-a'
        registerActiveChatKeyResolver(() => activeChatKey)

        startGeneration('chat-a', 'gen-a', 'live', 'char-a')
        startGeneration('chat-b', 'gen-b', 'live', 'char-b')

        // Active chat updates both per-chat stage and global compat store
        setGenerationStage('chat-a', 3, 'gen-a')
        expect(getGenerationStage('chat-a')).toBe(3)
        expect(get(chatProcessStage)).toBe(3)

        // Background chat updates ONLY its own per-chat stage, NOT global chatProcessStage
        setGenerationStage('chat-b', 1, 'gen-b')
        expect(getGenerationStage('chat-b')).toBe(1)
        expect(get(chatProcessStage)).toBe(3)

        // Switching foreground chat allows the newly foregrounded chat to drive chatProcessStage
        activeChatKey = 'chat-b'
        setGenerationStage('chat-b', 4, 'gen-b')
        expect(getGenerationStage('chat-b')).toBe(4)
        expect(get(chatProcessStage)).toBe(4)
    })

    it('marks stopFailedAt scoped to generationId and re-arms requestStop on Retry Stop with a fresh AbortController', () => {
        const ctl1 = new AbortController()
        registerAbort('bg-chat', ctl1)
        startGeneration('bg-chat', 'job-gen', 'background', 'char-a')

        expect(requestStop({ chatKey: 'bg-chat', generationId: 'job-gen' })).toBe('requested')
        expect(ctl1.signal.aborted).toBe(true)
        const firstStopAt = get(generationStates).get('bg-chat')?.stopRequestedAt
        expect(firstStopAt).toBeTypeOf('number')

        // Second click while still stopping is rejected
        expect(requestStop({ chatKey: 'bg-chat', generationId: 'job-gen' })).toBe('alreadyStopping')

        // Wrong generationId cannot mark stop failed
        markStopFailed('bg-chat', 'other-gen')
        expect(get(generationStates).get('bg-chat')?.stopFailedAt).toBeUndefined()

        // Matching generationId marks stopFailedAt
        markStopFailed('bg-chat', 'job-gen')
        expect(get(generationStates).get('bg-chat')?.stopFailedAt).toBeTypeOf('number')

        // Retry Stop clears stopFailedAt, advances stopRequestedAt, and attaches & aborts a fresh AbortController
        expect(requestStop({ chatKey: 'bg-chat', generationId: 'job-gen' })).toBe('requested')
        const afterRetry = get(generationStates).get('bg-chat')!
        expect(afterRetry.stopFailedAt).toBeUndefined()
        expect(afterRetry.stopRequestedAt!).toBeGreaterThan(firstStopAt!)
        expect(afterRetry.abortController).toBeDefined()
        expect(afterRetry.abortController).not.toBe(ctl1)
        expect(afterRetry.abortController!.signal.aborted).toBe(true)

        // Another immediate click while retry is in flight returns alreadyStopping again
        expect(requestStop({ chatKey: 'bg-chat', generationId: 'job-gen' })).toBe('alreadyStopping')
    })
})
