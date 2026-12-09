import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { createHarness } from './test/sendChatHarness'
import {
    canUseReversePromptWindow,
    losslessMessageFingerprints,
    losslessMessagesHash,
    MAX_REQUEST_TOKEN_PARTS,
    recordRequestTokenParts,
    requestTokenParts,
    selectSlidingChatWindow,
    type OpenAIChat,
} from './index.svelte'
import { risuChatParser } from '../parser/parser.svelte'
import {
    buildBestMatchCacheKey,
    getBestMatchCacheEntry,
    getBestMatchCacheStats,
    MAX_BEST_MATCH_CACHE,
    resetBestMatchCache,
    setBestMatchCacheEntry,
} from './scripts'
import { messageFingerprints, prefixFingerprint } from '../storage/chatFingerprint'

let h: ReturnType<typeof createHarness>
beforeEach(() => {
    h = createHarness()
})
afterEach(async () => {
    await h.cleanup()
})

describe('risuChatParser plain-prose fast path', () => {
    it('produces identical output to full parse across 500 varied strings (plain prose, CBS, legacy tags, edge cases)', () => {
        const charA = h.char('a')
        const chatA = h.chat('a')
        const charName = charA.name
        const userName = 'User a'

        // Deterministic PRNG for 500 reproducible strings
        let seed = 0x12345678
        const nextRand = () => {
            seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0
            return seed
        }

        const plainFragments = [
            'Hello world!',
            '안녕하세요, 테스트 문장입니다.',
            'Single { brace and } closing brace.',
            'Angle brackets <notatag> and <users> and <character> and <b>bold</b>.',
            'Numbers 12345, punctuation !@#$%^&*()_+-=[]|;:",.?/',
            'Emoji 🌟🔥✨ and multi-line\ntext with\ttabs.',
            'Hash # alone and #} without opener.',
            'Emptyish   spaces   only',
            'Quoted "string" and \'single\' quotes.',
            'Path C:\\Users\\test\\file.txt and https://example.com/?a=1&b=2',
        ]
        const specialFragments = [
            '<user>',
            '<USER>',
            '<char>',
            '<CHAR>',
            '<bot>',
            '<BoT>',
            '{{char}}',
            '{{user}}',
            '{{#if 1}}yes{{/if}}',
            '{{unclosed',
            '{#if 1}legacy#}',
            '{{getvar::score}}',
        ]

        // 500 mixed plain-prose and special strings
        for (let i = 0; i < 500; i++) {
            const count = 1 + (nextRand() % 4)
            let input = ''
            const hasSpecial = i % 5 === 0
            for (let j = 0; j < count; j++) {
                if (hasSpecial && j === count - 1) {
                    input += specialFragments[nextRand() % specialFragments.length]
                } else {
                    input += plainFragments[nextRand() % plainFragments.length]
                }
                if (j + 1 < count) input += ' '
            }

            const isPlain = !input.includes('{{') && !input.includes('{#') && !/<(?:user|char|bot)>/i.test(input)
            const actual = risuChatParser(input, { db: h.db, chara: charA, chat: chatA })

            if (isPlain) {
                // Verify plain prose returns exact input AND matches forcing full parser via an empty CBS block
                expect(actual).toBe(input)
                const marker = '{{#if 0}}x{{/if}}'
                const forcedFull = risuChatParser(input + marker, { db: h.db, chara: charA, chat: chatA })
                expect(actual).toBe(forcedFull)
            } else {
                // Verify special tags/CBS are still expanded properly
                if (input.includes('<user>') || input.includes('<USER>') || input.includes('{{user}}')) {
                    expect(actual).toContain(userName)
                }
                if (input.includes('<char>') || input.includes('<CHAR>') || input.includes('<bot>') || input.includes('<BoT>') || input.includes('{{char}}')) {
                    expect(actual).toContain(charName)
                }
            }
        }
    })

    it('still enforces null handling and callStack > 20 limit before fast path', () => {
        expect(risuChatParser(null as unknown as string)).toBe('')
        expect(risuChatParser(undefined as unknown as string)).toBe('')
        expect(risuChatParser('plain prose with no cbs', { callStack: 20 })).toBe('ERROR: Call stack limit reached')
        expect(risuChatParser('plain prose with no cbs', { callStack: 19 })).toBe('plain prose with no cbs')
    })
})

describe('selectSlidingChatWindow & canUseReversePromptWindow', () => {
    interface TestMsg {
        id: string
        text: string
        tokens: number
    }

    const formatMsg = async (msg: TestMsg, idx: number): Promise<{ chat: OpenAIChat; tokens: number }> => ({
        chat: { role: idx % 2 === 0 ? 'user' : 'assistant', content: `${idx}:${msg.text}`, memo: msg.id },
        tokens: msg.tokens,
    })

    it('matches forward build + trim bit-for-bit across tight, medium, exact-boundary, generous, depthPrompts, and overflow budgets', async () => {
        const messages: TestMsg[] = Array.from({ length: 200 }, (_, i) => ({
            id: `m-${i}`,
            text: `message-${i}`,
            tokens: 15 + ((i * 37) % 85),
        }))

        const scenarios = [
            {
                name: 'with examples + NewChat (not pre-counted) + firstMsg + depthPrompts',
                prefixChats: [
                    { role: 'user', content: 'example-u' } as OpenAIChat,
                    { role: 'assistant', content: 'example-a' } as OpenAIChat,
                    { role: 'system', content: '[Start a new chat]', memo: 'NewChat' } as OpenAIChat,
                    { role: 'assistant', content: 'greeting' } as OpenAIChat,
                ],
                prefixChatTokens: [40, 60, 12, 55],
                // Note: NewChat (12) is intentionally omitted from initialCurrentTokens, matching index.svelte.ts
                baseFixedWithoutPrefix: 300,
                depthPromptTokens: 175,
                newChatOmitted: 12,
            },
            {
                name: 'no prefix chats, with depthPrompts',
                prefixChats: [] as OpenAIChat[],
                prefixChatTokens: [] as number[],
                baseFixedWithoutPrefix: 200,
                depthPromptTokens: 90,
                newChatOmitted: 0,
            },
            {
                name: 'zero-token messages interleaved',
                prefixChats: [{ role: 'system', content: '[Start a new chat]', memo: 'NewChat' } as OpenAIChat],
                prefixChatTokens: [8],
                baseFixedWithoutPrefix: 150,
                depthPromptTokens: 45,
                newChatOmitted: 8,
            },
        ]

        // Exact boundary budgets derived from tail sums so we hit off-by-one boundaries (-1, 0, +1)
        const budgets = [100, 350, 480, 500, 520, 650, 900, 1500, 3000, 8000, 50000]

        for (const sc of scenarios) {
            const prefixSum = sc.prefixChatTokens.reduce((a, b) => a + b, 0)
            const initialCurrentTokens = sc.baseFixedWithoutPrefix + sc.depthPromptTokens + (prefixSum - sc.newChatOmitted)

            // Also compute exact single-token boundaries around the last 5 messages
            const fixedTokens = initialCurrentTokens - prefixSum
            const tail5 = messages.slice(-5).reduce((s, m) => s + m.tokens, 0)
            const exactBudgets = [...budgets, fixedTokens + tail5 - 1, fixedTokens + tail5, fixedTokens + tail5 + 1]

            for (const maxContextTokens of exactBudgets) {
                const forward = await selectSlidingChatWindow({
                    messages,
                    prefixChats: sc.prefixChats,
                    prefixChatTokens: sc.prefixChatTokens,
                    initialCurrentTokens,
                    maxContextTokens,
                    reverseWindow: false,
                    formatAndTokenize: formatMsg,
                })
                const reverse = await selectSlidingChatWindow({
                    messages,
                    prefixChats: sc.prefixChats,
                    prefixChatTokens: sc.prefixChatTokens,
                    initialCurrentTokens,
                    maxContextTokens,
                    reverseWindow: true,
                    formatAndTokenize: formatMsg,
                })

                expect(reverse.overflow, `${sc.name} @ budget=${maxContextTokens}`).toBe(forward.overflow)
                expect(reverse.currentTokens, `${sc.name} @ budget=${maxContextTokens}`).toBe(forward.currentTokens)
                expect(reverse.chats, `${sc.name} @ budget=${maxContextTokens}`).toEqual(forward.chats)
                expect(reverse.chatTokens, `${sc.name} @ budget=${maxContextTokens}`).toEqual(forward.chatTokens)
            }
        }
    })

    it('early-stops on a 2,000-message chat without formatting older dropped messages', async () => {
        const messages: TestMsg[] = Array.from({ length: 2000 }, (_, i) => ({
            id: `m-${i}`,
            text: `turn-${i}`,
            tokens: 200,
        }))

        const result = await selectSlidingChatWindow({
            messages,
            prefixChats: [{ role: 'assistant', content: 'greeting' } as OpenAIChat],
            prefixChatTokens: [100],
            initialCurrentTokens: 2000 + 100, // 2000 fixed (incl. depthPrompts) + 100 greeting
            maxContextTokens: 16000, // fits 70 messages of 200 tokens = 14000
            reverseWindow: true,
            formatAndTokenize: formatMsg,
        })

        expect(result.overflow).toBe(false)
        expect(result.chats).toHaveLength(70)
        expect(result.processedCount).toBe(71) // 70 kept + 1 overflowing trigger
        expect(result.processedCount).toBeLessThan(120)
        expect(result.chats[0].memo).toBe('m-1930')
        expect(result.chats[69].memo).toBe('m-1999')
        expect(result.currentTokens).toBe(16000)
    })

    it('gates reverse window strictly against HypaV3, non-standard ranges, editprocess plugins, Lua/code triggers, and stateful CBS', () => {
        const base = {
            hasHypaV3: false,
            promptTemplate: [{ type: 'chat', rangeStart: 0, rangeEnd: 'end' as const }],
            pluginEditProcessCount: 0,
            triggers: [] as { effect?: { type?: string }[] }[],
            editProcessScripts: [] as { type?: string; in?: string; out?: string; flag?: string }[],
            messageCount: 100,
        }

        expect(canUseReversePromptWindow(base)).toBe(true)
        expect(canUseReversePromptWindow({ ...base, promptTemplate: [{ type: 'chat', rangeStart: -1000, rangeEnd: 'end' }] })).toBe(true)
        expect(canUseReversePromptWindow({ ...base, hasHypaV3: true })).toBe(false)
        expect(canUseReversePromptWindow({ ...base, messageCount: 0 })).toBe(false)
        expect(canUseReversePromptWindow({ ...base, pluginEditProcessCount: 1 })).toBe(false)
        expect(canUseReversePromptWindow({ ...base, promptTemplate: [{ type: 'chat', rangeStart: 2, rangeEnd: 'end' }] })).toBe(false)
        expect(canUseReversePromptWindow({ ...base, promptTemplate: [{ type: 'chat', rangeStart: 0, rangeEnd: -2 }] })).toBe(false)
        expect(canUseReversePromptWindow({ ...base, triggers: [{ effect: [{ type: 'triggerlua' }] }] })).toBe(false)
        expect(canUseReversePromptWindow({ ...base, triggers: [{ effect: [{ type: 'triggercode' }] }] })).toBe(false)
        for (const macro of ['setvar', 'addvar', 'setdefaultvar', 'settempvar', 'calc']) {
            expect(canUseReversePromptWindow({
                ...base,
                editProcessScripts: [{ type: 'editprocess', in: 'x', out: `{{${macro}::a::1}}` }],
            })).toBe(false)
        }
        // Non-editprocess stateful script does not block reverse window
        expect(canUseReversePromptWindow({
            ...base,
            editProcessScripts: [{ type: 'editoutput', in: 'x', out: '{{setvar::a::1}}' }],
        })).toBe(true)
        // Stateless editprocess script does not block reverse window
        expect(canUseReversePromptWindow({
            ...base,
            editProcessScripts: [{ type: 'editprocess', in: 'foo', out: 'bar' }],
        })).toBe(true)
    })
})

describe('lossless trigger diff (W5 Guardrail #1)', () => {
    it('detects explicit null property toggle that messageFingerprints/canon silently drops', () => {
        const before = [{ role: 'char', data: 'hello', chatId: 'm-1' }]
        const afterNullSet = [{ role: 'char', data: 'hello', chatId: 'm-1', saying: null }]

        // Confirm why standard messageFingerprints is insufficient here:
        const stdBefore = prefixFingerprint(messageFingerprints(before), before.length)
        const stdAfter = prefixFingerprint(messageFingerprints(afterNullSet), afterNullSet.length)
        expect(stdAfter).toBe(stdBefore)

        // Lossless canonMetadata-based diff MUST detect the explicit null mutation:
        expect(losslessMessageFingerprints(afterNullSet)).not.toEqual(losslessMessageFingerprints(before))
        expect(losslessMessagesHash(afterNullSet)).not.toBe(losslessMessagesHash(before))

        // Clearing the null property back restores the original hash:
        const afterCleared = [{ role: 'char', data: 'hello', chatId: 'm-1' }]
        expect(losslessMessagesHash(afterCleared)).toBe(losslessMessagesHash(before))
    })
})

describe('bounded runtime caches (requestTokenParts & bestMatchCache)', () => {
    it('bounds requestTokenParts at 64 keys by pruning oldest entries', () => {
        for (const k of Object.keys(requestTokenParts)) {
            delete requestTokenParts[k]
        }
        for (let i = 0; i < 100; i++) {
            recordRequestTokenParts(`req-${i}`, [{ name: 'prompt', tokens: i }])
        }
        const keys = Object.keys(requestTokenParts)
        expect(keys.length).toBeLessThanOrEqual(MAX_REQUEST_TOKEN_PARTS)
        expect(requestTokenParts['req-0']).toBeUndefined()
        expect(requestTokenParts['req-35']).toBeUndefined()
        expect(requestTokenParts['req-99']).toEqual([{ name: 'prompt', tokens: 99 }])
    })

    it('bounds bestMatchCache at 256 entries with compact hash keys even for 5,000 assets', () => {
        resetBestMatchCache()
        const hugeAssetList = Array.from({ length: 5000 }, (_, i) => `character_sprite_expression_variant_${i}`)
        const keyA = buildBestMatchCacheKey('char-1', 'chat-1', hugeAssetList, 'smile')
        const keyB = buildBestMatchCacheKey('char-1', 'chat-1', [...hugeAssetList, 'extra'], 'smile')
        expect(keyA.length).toBeLessThan(128)
        expect(keyA).not.toBe(keyB)

        // Length prefix prevents boundary collision between ['a\0b'] and ['a', 'b']
        const k1 = buildBestMatchCacheKey('c', 't', ['a\0b'], 'x')
        const k2 = buildBestMatchCacheKey('c', 't', ['a', 'b'], 'x')
        expect(k1).not.toBe(k2)

        for (let i = 0; i < 400; i++) {
            const k = buildBestMatchCacheKey('char-1', 'chat-1', hugeAssetList, `asset-${i}`)
            setBestMatchCacheEntry(k, `matched-${i}`)
        }
        const stats = getBestMatchCacheStats()
        expect(stats.size).toBe(MAX_BEST_MATCH_CACHE)
        expect(stats.maxKeyLength).toBeLessThan(256)

        const oldestKey = buildBestMatchCacheKey('char-1', 'chat-1', hugeAssetList, 'asset-0')
        const newestKey = buildBestMatchCacheKey('char-1', 'chat-1', hugeAssetList, 'asset-399')
        expect(getBestMatchCacheEntry(oldestKey)).toBeUndefined()
        expect(getBestMatchCacheEntry(newestKey)).toBe('matched-399')
    })
})
