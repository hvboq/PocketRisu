import { beforeEach, describe, expect, it, vi } from 'vitest'
import { writable } from 'svelte/store'

const mockState = vi.hoisted(() => ({
    db: {
        username: 'Traveler',
        loreBookDepth: 4,
        loreBookToken: 100000,
        characters: [] as any[],
        globalChatVariables: {} as Record<string, string>,
    } as any,
}))

vi.mock('../stores.svelte', () => {
    const selectedCharID = writable(0)
    return {
        DBState: mockState,
        selectedCharID,
        selIdState: { selId: 0 },
        CharEmotion: writable({}),
        ReloadGUIPointer: writable(0),
        ReloadChatPointer: writable({}),
        CurrentTriggerIdStore: writable(null),
    }
})

vi.mock('../tokenizer', () => ({
    tokenize: async (s: string) => Math.max(1, Math.ceil(s.length / 4)),
}))

vi.mock('../globalApi.svelte', () => ({
    downloadFile: vi.fn(),
    saveAsset: vi.fn(),
    prefetchAssetManifests: vi.fn(),
    aiWatermarkingLawApplies: () => false,
    getFileSrc: async () => '',
}))

vi.mock('../alert', () => ({
    alertError: vi.fn(),
    notifySuccess: vi.fn(),
}))

vi.mock('./modules', () => ({
    getModuleLorebooks: () => [],
}))

import { loadLoreBookV3Prompt } from './lorebook.svelte'
import type { Chat, Message, character, loreBook } from '../storage/database.svelte'

function makeLore(overrides: Partial<loreBook>): loreBook {
    return {
        key: '',
        comment: '',
        content: '',
        mode: 'normal',
        insertorder: 100,
        alwaysActive: false,
        secondkey: '',
        selective: false,
        useRegex: false,
        ...overrides,
    }
}

function makeFixture(messages: Message[], globalLore: loreBook[], extraChars: character[] = []) {
    const chat: Chat = {
        message: messages,
        note: '',
        name: 'Test Chat',
        localLore: [],
        scriptstate: {},
        id: 'chat-1',
    } as any
    const char: character = {
        chaId: 'char-main',
        name: 'Aria',
        type: 'character',
        chatPage: 0,
        chats: [chat],
        globalLore,
        loreSettings: {
            scanDepth: 4,
            tokenBudget: 100000,
            recursiveScanning: true,
            fullWordMatching: false,
        },
    } as any
    mockState.db.characters = [char, ...extraChars]
    return { char, chat }
}

/**
 * Reference implementation of the original uncached searchMatch logic
 * for golden bit-for-bit matchLog verification across varied scanDepths.
 */
function referenceSearchMatch(
    messages: Message[],
    char: character,
    recursivePrompt: { prompt: string; source: string; data: string }[],
    matchLog: { prompt: string; source: string; activated: string }[],
    arg: {
        keys: string[]
        searchDepth: number
        regex: boolean
        fullWordMatching: boolean
        all?: boolean
        dontSearchWhenRecursive: boolean
    },
): boolean {
    const sliced = messages.slice(messages.length - arg.searchDepth, messages.length)
    const keys = arg.keys.map((k) => k.trim()).filter((k) => k.length > 0)
    const findChar = (id: string) => mockState.db.characters.find((c: any) => c.chaId === id)
    let mList = sliced.map((msg, i) => {
        if (msg.role === 'user') {
            return {
                source: `message ${i} by user`,
                prompt: `\x01{{${mockState.db.username}}}:` + msg.data + '\x01',
                data: msg.data,
            }
        }
        return {
            source: `message ${i} by char`,
            prompt: `\x01{{${msg.name ?? (msg.saying ? findChar(msg.saying)?.name : null) ?? char.name}}}:` + msg.data + '\x01',
            data: msg.data,
        }
    }).concat(
        arg.dontSearchWhenRecursive ? [] : recursivePrompt.map((msg) => ({
            source: 'lorebook ' + msg.source,
            prompt: msg.prompt,
            data: msg.data,
        })),
    )

    if (arg.regex) {
        const regexes: { regex: RegExp; source: string }[] = []
        for (const regexString of keys) {
            const parsed = regexString.match(/^\/([\s\S]*)\/([dgimsuvy]*)$/)
            if (!parsed) return false
            try {
                regexes.push({ regex: new RegExp(parsed[1], parsed[2]), source: regexString })
            } catch {
                return false
            }
        }
        for (const mText of mList) {
            for (const { regex, source } of regexes) {
                regex.lastIndex = 0
                if (regex.test(mText.data)) {
                    matchLog.push({ prompt: mText.prompt, source: mText.source, activated: source })
                    return true
                }
            }
        }
        return false
    }

    mList = mList.map((m) => ({
        source: m.source,
        prompt: m.prompt.toLocaleLowerCase().replace(/\{\{\/\/(.+?)\}\}/g, '').replace(/\{\{comment:(.+?)\}\}/g, ''),
        data: m.data.toLocaleLowerCase().replace(/\{\{\/\/(.+?)\}\}/g, '').replace(/\{\{comment:(.+?)\}\}/g, ''),
    }))

    const allMode = arg.all ?? false
    let allModeMatched = true
    for (const m of mList) {
        let mText = m.data
        if (arg.fullWordMatching) {
            const splited = mText.split(' ')
            for (const key of keys) {
                if (splited.includes(key.toLocaleLowerCase())) {
                    matchLog.push({ prompt: m.prompt, source: m.source, activated: key })
                    if (!allMode) return true
                } else if (allMode) {
                    allModeMatched = false
                }
            }
        } else {
            mText = mText.replace(/ /g, '')
            for (const key of keys) {
                const realKey = key.toLocaleLowerCase().replace(/ /g, '')
                if (mText.includes(realKey)) {
                    matchLog.push({ prompt: m.prompt, source: m.source, activated: key })
                    if (!allMode) return true
                } else if (allMode) {
                    allModeMatched = false
                }
            }
        }
    }
    return allMode && allModeMatched
}

beforeEach(() => {
    mockState.db.username = 'Traveler'
    mockState.db.loreBookDepth = 4
    mockState.db.loreBookToken = 100000
    mockState.db.characters = []
})

describe('loadLoreBookV3Prompt pre-normalized scan cache', () => {
    it('preserves exact relative-index matchLog source across differing per-entry scanDepths (W5 Guardrail)', async () => {
        const guest = { chaId: 'guest-1', name: 'Lyra', type: 'character', chats: [], globalLore: [] } as any
        const messages: Message[] = [
            { role: 'user', data: 'old message 0' },
            { role: 'char', data: 'old message 1', saying: 'guest-1' },
            { role: 'user', data: 'mention crystal {{//hidden comment}} here' },
            { role: 'char', data: 'echoing starlight and crystal', saying: 'guest-1' },
            { role: 'user', data: 'final turn about eclipse' },
        ]
        // Same message (index 2: 'mention crystal ...') sits at:
        // - relative index 0 when scanDepth = 3 (slice [2,3,4])
        // - relative index 2 when scanDepth = 5 (slice [0,1,2,3,4])
        // - relative index 1 when scanDepth = 4 (slice [1,2,3,4])
        const lore: loreBook[] = [
            makeLore({
                comment: 'depth-3',
                key: 'crystal',
                content: '@@scan_depth 3\nDepth 3 lore',
                insertorder: 30,
            }),
            makeLore({
                comment: 'depth-4',
                key: 'crystal',
                content: '@@scan_depth 4\nDepth 4 lore',
                insertorder: 20,
            }),
            makeLore({
                comment: 'depth-5',
                key: 'crystal',
                content: '@@scan_depth 5\nDepth 5 lore',
                insertorder: 10,
            }),
            makeLore({
                comment: 'depth-exceeds-length',
                key: 'starlight',
                // messages.length = 5, scanDepth = 8 -> slice(5 - 8, 5) = slice(-3, 5) -> indices [2,3,4], starlight at relIdx = 1!
                content: '@@scan_depth 8\nExceeds depth lore',
                insertorder: 5,
            }),
        ]

        const { char, chat } = makeFixture(messages, lore, [guest])
        const actual = await loadLoreBookV3Prompt({ char, chat })

        // Compute expected matchLog using the uncached reference
        const expectedMatchLog: { prompt: string; source: string; activated: string }[] = []
        referenceSearchMatch(messages, char, [], expectedMatchLog, { keys: ['crystal'], searchDepth: 3, regex: false, fullWordMatching: false, dontSearchWhenRecursive: false })
        referenceSearchMatch(messages, char, [], expectedMatchLog, { keys: ['crystal'], searchDepth: 4, regex: false, fullWordMatching: false, dontSearchWhenRecursive: false })
        referenceSearchMatch(messages, char, [], expectedMatchLog, { keys: ['crystal'], searchDepth: 5, regex: false, fullWordMatching: false, dontSearchWhenRecursive: false })
        referenceSearchMatch(messages, char, [], expectedMatchLog, { keys: ['starlight'], searchDepth: 8, regex: false, fullWordMatching: false, dontSearchWhenRecursive: false })

        expect(actual.actives.map((a) => a.source)).toEqual(['depth-exceeds-length', 'depth-5', 'depth-4', 'depth-3'])
        expect(actual.matchLog).toEqual(expectedMatchLog)
        expect(actual.matchLog.map((m) => m.source)).toEqual([
            'message 0 by user',
            'message 1 by user',
            'message 2 by user',
            'message 1 by char',
        ])
    })

    it('matches fullWordMatching, regex, selective, exclude_keys_all, recursive chains, and no_recursive_search accurately', async () => {
        const messages: Message[] = [
            { role: 'user', data: 'the cat sat near the dragon {{comment:secret_ignored}}' },
            { role: 'char', data: 'A FIREBALL {{//ignored_key}} illuminates the cavern.' },
        ]
        const lore: loreBook[] = [
            // Full word matching: "cat" matches, "ca" must NOT match
            makeLore({
                comment: 'fw-hit',
                key: 'cat',
                content: '@@match_full_word\nCat lore triggers phoenix',
                insertorder: 100,
            }),
            makeLore({
                comment: 'fw-miss',
                key: 'ca',
                content: '@@match_full_word\nShould not match partial word',
                insertorder: 99,
            }),
            // Comments stripped: ignored_key and secret_ignored must NOT trigger
            makeLore({
                comment: 'comment-stripped',
                key: 'ignored_key, secret_ignored',
                content: 'Should never activate',
                insertorder: 98,
            }),
            // Regex match (case-sensitive vs case-insensitive) + raw prompt preserved in matchLog
            makeLore({
                comment: 'regex-hit',
                key: '/FIREBALL/',
                useRegex: true,
                content: 'Regex hit spawns obsidian',
                insertorder: 95,
            }),
            makeLore({
                comment: 'regex-invalid',
                key: '/[unclosed/',
                useRegex: true,
                content: 'Invalid regex must not throw',
                insertorder: 94,
            }),
            // Recursive hit from fw-hit ('phoenix') AND regex-hit ('obsidian')
            makeLore({
                comment: 'recursive-child',
                key: 'phoenix',
                selective: true,
                secondkey: 'obsidian',
                content: 'Recursive selective hit',
                insertorder: 90,
            }),
            // @@no_recursive_search must NOT match 'phoenix' which only appeared in recursive lore
            makeLore({
                comment: 'no-recursive-search',
                key: 'phoenix',
                content: '@@no_recursive_search\nShould not activate from recursion',
                insertorder: 85,
            }),
            // @@exclude_keys_all: exclude only if ALL listed messages match ALL exclude keys
            makeLore({
                comment: 'exclude-all-pass',
                key: 'dragon',
                content: '@@exclude_keys_all dragon, missingword\nSurvives exclude_keys_all',
                insertorder: 80,
            }),
        ]

        const { char, chat } = makeFixture(messages, lore)
        const actual = await loadLoreBookV3Prompt({ char, chat })
        const activeNames = actual.actives.map((a) => a.source)

        expect(activeNames).toContain('fw-hit')
        expect(activeNames).not.toContain('fw-miss')
        expect(activeNames).not.toContain('comment-stripped')
        expect(activeNames).toContain('regex-hit')
        expect(activeNames).not.toContain('regex-invalid')
        expect(activeNames).toContain('recursive-child')
        expect(activeNames).not.toContain('no-recursive-search')
        expect(activeNames).toContain('exclude-all-pass')

        // Verify regex matchLog keeps original-case raw prompt (not lowercased)
        const regexLog = actual.matchLog.find((m) => m.activated === '/FIREBALL/')
        expect(regexLog?.prompt).toContain('FIREBALL')
        expect(regexLog?.source).toBe('message 1 by char')

        // Verify recursive matchLog has 'lorebook ' prefix
        const recLog = actual.matchLog.find((m) => m.activated === 'phoenix')
        expect(recLog?.source).toBe('lorebook fw-hit')
    })

    it('scans 500 lorebook entries over a 2,000-message chat rapidly with pre-normalized cache', async () => {
        const messages: Message[] = Array.from({ length: 2000 }, (_, i) => ({
            role: i % 2 === 0 ? 'user' : 'char',
            data: i === 1995
                ? 'The ancient citadel holds trigger_alpha and trigger_beta in its vault.'
                : `Ordinary dialogue message number ${i} discussing weather and daily travel.`,
        }))

        const lore: loreBook[] = Array.from({ length: 500 }, (_, i) => {
            if (i === 10) {
                return makeLore({ comment: 'chain-1', key: 'trigger_alpha', content: 'Unlocks trigger_chain_2', insertorder: 500 })
            }
            if (i === 250) {
                return makeLore({ comment: 'chain-2', key: 'trigger_chain_2', content: 'Unlocks trigger_chain_3', insertorder: 400 })
            }
            if (i === 490) {
                return makeLore({ comment: 'chain-3', key: 'trigger_chain_3', content: 'Final recursive lore', insertorder: 300 })
            }
            return makeLore({
                comment: `entry-${i}`,
                key: `nonexistent_keyword_${i}, other_miss_${i}`,
                content: `Lore body ${i}`,
                insertorder: 100,
            })
        })

        const { char, chat } = makeFixture(messages, lore)
        char.loreSettings!.scanDepth = 10

        const t0 = performance.now()
        const result = await loadLoreBookV3Prompt({ char, chat })
        const elapsedMs = performance.now() - t0

        expect(result.actives.map((a) => a.source).sort()).toEqual(['chain-1', 'chain-2', 'chain-3'])
        // Generous upper bound for CI/Windows jitter while catching O(L*D) regressions
        expect(elapsedMs).toBeLessThan(250)
    })
})
