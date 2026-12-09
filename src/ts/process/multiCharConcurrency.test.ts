import { get } from 'svelte/store'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { createHarness, gate, io } from './test/sendChatHarness'
import { CharEmotion, DBState } from '../stores.svelte'
import { getChatVar, setChatVar, getGlobalChatVar, runWithParserContext } from '../parser/chatVar.svelte'
import { checkPersonaBinded, getUserName, getPersonaPrompt } from '../util'
import { getGenerationModelString } from './models/modelString'
import { getSendTarget, saveSendTargetIfHidden } from './sendTarget'
import { getModules } from './modules'
import { processScriptFull } from './scripts'
import { ParseMarkdown } from '../parser/parser.svelte'
import { requestChatData } from './request/request'

let h: ReturnType<typeof createHarness>
beforeEach(() => { h = createHarness() })
afterEach(async () => { await h.cleanup() })

describe('multi-character target isolation', () => {
    beforeEach(() => {
        h.char('a').defaultVariables = 'hp=100\nfaction=alpha'
        h.chat('a').scriptstate.$score = '10'
        h.chat('b').scriptstate.$score = '99'
        h.db.globalChatVariables.toggle_mode = 'global-val'
    })

    it('isolates chat variables, toggle snapshots, and bound personas under runWithParserContext', () => {
        const charA = DBState.db.characters[0]
        const chatA = charA.chats[0]
        const charB = DBState.db.characters[1]
        const chatB = charB.chats[0]

        // Outside parser context, globals resolve to selectedCharID (Character B)
        expect(getChatVar('score')).toBe('99')
        expect(getUserName()).toBe('User b')
        expect(getPersonaPrompt()).toBe('persona-prompt-b')
        expect(getGlobalChatVar('toggle_mode')).toBe('global-val')

        // Inside Character A's parser context (while selectedCharID still points at B),
        // variable reads/writes, persona, and toggle snapshot all stay bound to Character A.
        runWithParserContext(
            { char: charA, chat: chatA, toggleSnapshot: { toggle_mode: 'snap-a' } },
            () => {
                expect(getChatVar('score')).toBe('10')
                expect(getChatVar('faction')).toBe('alpha')
                expect(getGlobalChatVar('toggle_mode')).toBe('snap-a')
                expect(checkPersonaBinded()?.id).toBe('persona-a')
                expect(getUserName()).toBe('User a')
                expect(getPersonaPrompt()).toBe('persona-prompt-a')

                // Writing a variable mutates chatA without touching chatB
                expect(setChatVar('score', '42')).toBe(true)

                // Nested context inherits outer chat/toggle when omitted
                runWithParserContext({ char: charA }, () => {
                    expect(getChatVar('score')).toBe('42')
                    expect(getGlobalChatVar('toggle_mode')).toBe('snap-a')
                })
            },
        )

        expect(chatA.scriptstate.$score).toBe('42')
        expect(chatB.scriptstate.$score).toBe('99')
        expect(getUserName()).toBe('User b')
    })

    it('resolves modelPreset string for an explicit background chat', () => {
        const chatA = DBState.db.characters[0].chats[0]
        // UI points at Character B (index 1)
        expect(getGenerationModelString()).toBe('Preset b')
        // Explicit chat parameter resolves Character A's bound preset
        expect(getGenerationModelString(undefined, chatA)).toBe('Preset a')
    })

    it('targets explicit character/chat ids and tracks hidden chats for save', () => {
        const target = getSendTarget('char-a', 'chat-a1')
        expect(target).toEqual({ chaId: 'char-a', chatId: 'chat-a1' })

        // selectedCharID is currently Character B (1), so Character A's chat is hidden and queued for save
        saveSendTargetIfHidden(target)
        expect(io.trackChatForSave).toHaveBeenCalledWith('char-a', 'chat-a1')
        expect(io.requestImmediateSave).toHaveBeenCalledTimes(1)
    })
})

it('resolves the bound persona’s $embedded module on alternating background lookups', () => {
    const lookup = (id: string) => getModules({ char: h.char(id), chat: h.chat(id) })
        .map(m => [m.id, m.lorebook?.[0]?.content])
    expect([lookup('a'), lookup('b'), lookup('a')]).toEqual([
        [['$embedded', 'embedded-lore-a']], [['$embedded', 'embedded-lore-b']], [['$embedded', 'embedded-lore-a']],
    ])
})

it('reevaluates CBS replacements and runs side effects on repeated identical regex inputs', async () => {
    for (const id of ['a', 'b']) {
        h.char(id).customscript = [
            { type: 'editoutput', in: 'read', out: '{{getvar::score}}', comment: 'score' },
            { type: 'editoutput', in: 'mood', out: '@@emo happy', comment: 'mood' },
        ]
        h.char(id).emotionImages = [['happy', 'image-' + id]]
    }
    const edit = (id: string, data: string) => processScriptFull(h.char(id), data, 'editoutput', 0, {}, { chat: h.chat(id) })
    expect((await Promise.all([edit('a', 'read'), edit('b', 'read')])).map(r => r.data)).toEqual(['a1-score', 'b1-score'])
    h.chat('a').scriptstate.$score = 'changed'
    expect((await edit('a', 'read')).data).toBe('changed')
    for (let repeat = 0; repeat < 2; repeat++) {
        expect((await Promise.all([edit('a', 'mood'), edit('b', 'mood')])).map(r => r.emoChanged)).toEqual([true, true])
    }
    for (const id of ['a', 'b']) {
        expect(get(CharEmotion)['char-' + id].map(e => e[1])).toEqual(['image-' + id, 'image-' + id])
    }
})

it('resolves concurrent source::char and source::user assets from each render’s owner', async () => {
    const resolvingA = gate()
    const resumeA = gate()
    for (const id of ['a', 'b']) {
        h.char(id).chatPage = 0
        h.char(id).image = 'char-image-' + id
        h.db.personas.find(p => p.id === 'persona-' + id)!.icon = 'user-icon-' + id
    }
    io.getFileSrc.mockImplementation(async path => {
        if (path === 'char-image-a') { resolvingA.open(); await resumeA.reached }
        return '/assets/' + path
    })
    const render = (id: string) => ParseMarkdown('{{source::char}} + {{source::user}}', h.char(id), 'notrim')
    const a = render('a')
    try {
        await resolvingA.reached
        const b = await render('b')
        expect(b).toContain('/assets/char-image-b + /assets/user-icon-b')
        resumeA.open()
        expect(await a).toContain('/assets/char-image-a + /assets/user-icon-a')
    } finally {
        resumeA.open()
        await a
        expect(io.getFileSrc.mock.calls.length).toBeGreaterThanOrEqual(0)
        io.getFileSrc.mockImplementation(async path => '/assets/' + path)
    }
})

it('does not retry main or aux requests through requestChatData on ModelJobConnectionLostError', async () => {
    h.db.nodeOnlyServerSideRequests = true
    h.db.requestRetrys = 2
    const charA = h.char('a')
    const chatA = h.chat('a')
    const nonStreamPreset = {
        ...h.db.modelPresets[0],
        id: 'preset-nonstream',
        useStreaming: false,
        profileSnapshot: {
            ...h.db.modelPresets[0].profileSnapshot,
            capabilities: [],
        },
    }
    h.db.modelPresets.push(nonStreamPreset)
    chatA.modelBinding = { main: nonStreamPreset.id, sub: nonStreamPreset.id, separateAux: false, aux: {} }

    for (const lookupStatus of [503, 404]) {
        const calls: string[] = []
        const spy = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
            const url = String(input)
            calls.push(`${init?.method ?? 'GET'} ${url}`)
            if (url === '/api/model-jobs' && init?.method === 'POST') {
                throw new TypeError('Failed to fetch')
            }
            if (url.startsWith('/api/model-jobs?generationId=')) {
                return new Response('{}', { status: lookupStatus })
            }
            throw new Error(`Unexpected direct or extra call: ${url}`)
        })
        try {
            const mainRes = await requestChatData({
                formated: [{ role: 'user', content: 'hi' }],
                bias: {},
                useStreaming: false,
                currentChar: charA,
                currentChat: chatA,
                realChatId: chatA.id,
            }, 'model')
            expect(mainRes).toMatchObject({ type: 'fail', noRetry: true })
            expect(calls.filter((c) => c === 'POST /api/model-jobs')).toHaveLength(1)
            expect(calls.some((c) => c.includes('/proxy2'))).toBe(false)

            calls.length = 0
            const auxRes = await requestChatData({
                formated: [{ role: 'user', content: 'translate me' }],
                bias: {},
                useStreaming: false,
                noMultiGen: true,
                currentChar: charA,
                currentChat: chatA,
            }, 'translate')
            expect(auxRes).toMatchObject({ type: 'fail', noRetry: true })
            expect(calls.filter((c) => c === 'POST /api/model-jobs')).toHaveLength(1)
            expect(calls.some((c) => c.includes('/proxy2'))).toBe(false)
        } finally {
            spy.mockRestore()
        }
    }
})
