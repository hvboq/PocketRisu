import { get } from 'svelte/store'
import { beforeEach, expect, it } from 'vitest'
import { endGeneration, startGeneration } from '../process/generationState'
import { activityByCharacter, forgetCharacter, forgetChat, getUnreadReply, markReplyViewed,
    recordReplyReady, replyKey, resetReplyActivity, totalRunningChats, totalUnreadChats, unreadReplies } from './replyActivity'

const a = { chaId: 'a', chatId: 'a1', runId: 'first', messageId: 'm1', completedAt: 10 }
const b = { chaId: 'b', chatId: 'b1', runId: 'other', messageId: 'm2', completedAt: 15 }

beforeEach(() => { resetReplyActivity() })

it('acknowledges only the matching character, chat and run and ignores replay after viewing', () => {
    recordReplyReady(a)
    const replacement = { ...a, messageId: 'm3', runId: 'next', completedAt: 20 }
    recordReplyReady(replacement)
    recordReplyReady({ ...a, runId: 'older', completedAt: 5 })
    markReplyViewed(a, a.runId)
    markReplyViewed({ ...a, chaId: 'b' }, 'next')
    expect(getUnreadReply(get(unreadReplies), a)).toEqual(replacement)
    markReplyViewed(a, 'next')
    recordReplyReady(replacement)
    recordReplyReady(a)
    expect(get(totalUnreadChats)).toBe(0)
})

it('groups live and recovered runs with unread chats and forgets only the selected targets', () => {
    const a2 = { ...a, chatId: 'a2', runId: 'a2-run' }
    recordReplyReady(a)
    recordReplyReady(a2)
    recordReplyReady(b)
    startGeneration('a3', 'a3-run', 'live', 'a')
    startGeneration('b1', 'b-run', 'background', 'b')
    try {
        expect(get(totalUnreadChats)).toBe(3)
        expect(get(totalRunningChats)).toBe(2)
        expect([...get(activityByCharacter)]).toEqual([
            ['a', { running: [{ chaId: 'a', chatId: 'a3' }], unread: [a, a2] }],
            ['b', { running: [{ chaId: 'b', chatId: 'b1' }], unread: [b] }],
        ])
        forgetChat(a2)
        expect([...get(unreadReplies).keys()]).toEqual([replyKey(a), replyKey(b)])
        forgetCharacter('a')
        expect([...get(unreadReplies).values()]).toEqual([b])
        expect(get(totalRunningChats)).toBe(2)
        expect(get(totalUnreadChats)).toBe(1)
    } finally { endGeneration('a3'); endGeneration('b1') }
    expect([...get(activityByCharacter)]).toEqual([['b', { running: [], unread: [b] }]])
    expect(get(totalRunningChats)).toBe(0)
})

it('isolates unread replies for the same chatId across distinct character owners', () => {
    const dupA = { chaId: 'a', chatId: 'dup', runId: 'run-a', messageId: 'm-a', completedAt: 10 }
    const dupB = { chaId: 'b', chatId: 'dup', runId: 'run-b', messageId: 'm-b', completedAt: 20 }
    recordReplyReady(dupA)
    recordReplyReady(dupB)

    const map = get(unreadReplies)
    expect(get(totalUnreadChats)).toBe(2)
    expect(getUnreadReply(map, { chaId: 'a', chatId: 'dup' })).toEqual(dupA)
    expect(getUnreadReply(map, { chaId: 'b', chatId: 'dup' })).toEqual(dupB)
    expect([...get(activityByCharacter)]).toEqual([
        ['a', { running: [], unread: [dupA] }],
        ['b', { running: [], unread: [dupB] }],
    ])

    markReplyViewed({ chaId: 'a', chatId: 'dup' }, 'run-a')
    expect(get(totalUnreadChats)).toBe(1)
    expect(getUnreadReply(get(unreadReplies), { chaId: 'a', chatId: 'dup' })).toBeUndefined()
    expect(getUnreadReply(get(unreadReplies), { chaId: 'b', chatId: 'dup' })).toEqual(dupB)
})

