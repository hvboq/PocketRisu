import { writable } from 'svelte/store'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { DBState, selectedCharID } from 'src/ts/stores.svelte'
import {
    createSendContext,
    getActiveSendContext,
    resolveSendTarget,
    snapshotChatToggles,
    snapshotPresetForChat,
    withSendContext,
} from './sendContext'
import { getChatVar, getGlobalChatVar, setChatVar } from 'src/ts/parser/chatVar.svelte'
import { risuChatParser } from 'src/ts/parser/parser.svelte'
import { checkPersonaBinded, getUserName } from 'src/ts/util'
import { getModules, refreshModules } from './modules'

vi.mock(import('src/ts/stores.svelte'), () => {
    const selected = writable(0)
    return {
        DBState: { db: {} as any },
        selIdState: { selId: 0 },
        selectedCharID: selected,
        CurrentTriggerIdStore: writable(null),
        HideIconStore: writable(false),
        moduleBackgroundEmbedding: writable(''),
        ReloadGUIPointer: writable(0),
    } as unknown as typeof import('src/ts/stores.svelte')
})

vi.mock(import('src/ts/storage/database.svelte'), () => ({
    appVer: '2026.2.291',
    getDatabase: () => DBState.db,
    getCurrentCharacter: () => {
        let id = 0
        selectedCharID.subscribe((v) => { id = v })()
        return DBState.db.characters?.[id]
    },
    getCurrentChat: () => {
        let id = 0
        selectedCharID.subscribe((v) => { id = v })()
        const c = DBState.db.characters?.[id]
        return c?.chats?.[c.chatPage]
    },
    setCurrentCharacter: () => {},
}))

vi.mock(import('src/ts/globalApi.svelte'), () => ({
    aiWatermarkingLawApplies: () => false,
    getFileSrc: () => Promise.resolve(''),
    prefetchAssetManifests: () => {},
    resolvePrioritizedAssetManifestNames: async () => ({}),
}))

function buildTestDb() {
    const charA = {
        chaId: 'char-a',
        name: 'Alice',
        nickname: 'Ali',
        type: 'character',
        chatPage: 0,
        defaultVariables: 'mood=happy',
        modules: ['mod-a'],
        firstMessage: 'Hello from Alice',
        alternateGreetings: [],
        chats: [
            {
                id: 'chat-a1',
                name: 'Chat A1',
                note: 'Note A1',
                bindedPersona: 'persona-a',
                bindedBotPreset: 'preset-a',
                modules: [],
                localLore: [],
                fmIndex: -1,
                scriptstate: { $hp: '100' },
                savedToggleValues: { toggle_mode: 'A' },
                savedToggleUnsetKeys: ['toggle_only_b'],
                message: [
                    { role: 'user', data: 'Hi Ali' },
                    { role: 'char', data: 'Hi from A1' },
                ],
            },
            {
                id: 'chat-a2',
                name: 'Chat A2',
                note: 'Note A2',
                modules: [],
                localLore: [],
                fmIndex: -1,
                scriptstate: { $hp: '20' },
                message: [{ role: 'char', data: 'Other chat' }],
            },
        ],
    }

    const charB = {
        chaId: 'char-b',
        name: 'Bob',
        type: 'character',
        chatPage: 0,
        defaultVariables: 'mood=grumpy',
        modules: ['mod-b'],
        firstMessage: 'Hello from Bob',
        alternateGreetings: [],
        chats: [
            {
                id: 'chat-b1',
                name: 'Chat B1',
                note: 'Note B1',
                bindedPersona: 'persona-b',
                bindedBotPreset: 'preset-b',
                modules: [],
                localLore: [],
                fmIndex: -1,
                scriptstate: { $hp: '50' },
                savedToggleValues: { toggle_mode: 'B', toggle_only_b: '1' },
                message: [
                    { role: 'user', data: 'Hi Bob' },
                    { role: 'char', data: 'Hi from B1' },
                ],
            },
        ],
    }

    return {
        characters: [charA, charB],
        username: 'DefaultUser',
        userIcon: '',
        personaPrompt: 'DefaultPersona',
        personas: [
            { id: 'persona-a', name: 'PersonaUserA', personaPrompt: 'PromptA', icon: '' },
            { id: 'persona-b', name: 'PersonaUserB', personaPrompt: 'PromptB', icon: '' },
        ],
        modules: [
            { id: 'mod-a', name: 'ModA', namespace: 'nsA', lorebook: [], regex: [], trigger: [] },
            { id: 'mod-b', name: 'ModB', namespace: 'nsB', lorebook: [], regex: [], trigger: [] },
        ],
        enabledModules: [],
        globalChatVariables: { toggle_mode: 'B', toggle_only_b: '1', toggle_shared: 'ON' },
        templateDefaultVariables: '',
        customPromptTemplateToggle: '',
        moduleIntergration: '',
        disableToggleBinding: false,
        botPresetsId: 1,
        botPresets: [
            {
                id: 'preset-a',
                name: 'PresetA',
                mainPrompt: 'MAIN_A',
                jailbreak: 'JB_A',
                globalNote: 'GN_A',
                promptPreprocess: false,
                temperature: 65,
                maxContext: 12000,
                maxResponse: 1000,
                frequencyPenalty: 0,
                PresensePenalty: 0,
                formatingOrder: ['main', 'chats'],
                bias: [],
                aiModel: 'model-a',
                subModel: 'sub-a',
                ooba: {},
                ainconfig: {},
                regex: [{ type: 'editoutput', in: 'x', out: 'y', flag: '', ableFlag: false, comment: 'ra' }],
            },
            {
                id: 'preset-b',
                name: 'PresetB',
                mainPrompt: 'MAIN_B',
                jailbreak: 'JB_B',
                globalNote: 'GN_B',
                promptPreprocess: true,
                temperature: 90,
                maxContext: 32000,
                maxResponse: 2000,
                frequencyPenalty: 0,
                PresensePenalty: 0,
                formatingOrder: ['main', 'chats'],
                bias: [],
                aiModel: 'model-b',
                subModel: 'sub-b',
                ooba: {},
                ainconfig: {},
                regex: [{ type: 'editoutput', in: 'p', out: 'q', flag: '', ableFlag: false, comment: 'rb' }],
            },
        ],
        mainPrompt: 'MAIN_B',
        jailbreak: 'JB_B',
        globalNote: 'GN_B',
        aiModel: 'model-b',
        subModel: 'sub-b',
        maxContext: 32000,
        maxResponse: 2000,
        temperature: 90,
        frequencyPenalty: 0,
        PresensePenalty: 0,
        formatingOrder: ['main', 'chats'],
        bias: [],
        presetRegex: [{ type: 'editoutput', in: 'p', out: 'q', flag: '', ableFlag: false, comment: 'rb' }],
        jailbreakToggle: true,
        chainOfThought: false,
        automaticCachePoint: false,
        removeIncompleteResponse: false,
        autoContinueMinTokens: 0,
        autoContinueChat: false,
        promptInfoInsideChat: false,
        promptTextInfoInsideChat: false,
        additionalPrompt: '',
        descriptionPrefix: '',
        igpPrompt: '',
    } as any
}

beforeEach(() => {
    DBState.db = buildTestDb()
    selectedCharID.set(0)
    refreshModules()
})

describe('sendContext isolation', () => {
    it('resolveSendTarget stays pinned across character switch, chatPage switch, array reorder, and unshift', () => {
        const target = { chaId: 'char-a', chatId: 'chat-a1' }
        expect(resolveSendTarget(target)?.charIndex).toBe(0)
        expect(resolveSendTarget(target)?.chatIndex).toBe(0)

        // User switches character, changes charA.chatPage, reorders characters, and unshifts a new chat onto charA
        selectedCharID.set(1)
        DBState.db.characters[0].chatPage = 1
        DBState.db.characters[0].chats.unshift({ id: 'chat-a-new', message: [] } as any)
        DBState.db.characters.reverse()

        const resolved = resolveSendTarget(target)
        expect(resolved?.char.chaId).toBe('char-a')
        expect(resolved?.chat.id).toBe('chat-a1')
        expect(resolved?.charIndex).toBe(1)
        expect(resolved?.chatIndex).toBe(1)
    })

    it('snapshots toggles and bound preset for Chat A without mutating global DB (currently active Preset B)', () => {
        const charA = DBState.db.characters[0]
        const chatA1 = charA.chats[0]

        const toggles = snapshotChatToggles(chatA1, DBState.db)
        expect(toggles).toEqual({
            toggle_mode: 'A',
            toggle_shared: 'ON',
        })
        expect(toggles.toggle_only_b).toBeUndefined()

        const preset = snapshotPresetForChat(chatA1, DBState.db)
        expect(preset.presetName).toBe('PresetA')
        expect(preset.mainPrompt).toBe('MAIN_A')
        expect(preset.aiModel).toBe('model-a')
        expect(preset.maxContext).toBe(12000)
        expect(preset.presetRegex[0].comment).toBe('ra')

        // Global DB remains untouched on PresetB / Toggles B
        expect(DBState.db.mainPrompt).toBe('MAIN_B')
        expect(DBState.db.globalChatVariables.toggle_mode).toBe('B')
    })

    it('isolates CBS, chatVar, global toggle, persona, and module helpers while selectedCharID points to Character B', () => {
        const charA = DBState.db.characters[0]
        const chatA1 = charA.chats[0]
        const ctxA = createSendContext(charA, chatA1, DBState.db, 'gen-a')
        ctxA.triggerId = 'btn-a'

        // Switch active selection to Char B + Char A's other chat + reorder characters
        selectedCharID.set(1)
        charA.chatPage = 1
        DBState.db.characters.reverse()

        withSendContext(ctxA, () => {
            expect(getActiveSendContext()).toBe(ctxA)
            expect(getUserName()).toBe('PersonaUserA')
            expect(checkPersonaBinded()?.id).toBe('persona-a')
            expect(getChatVar('hp')).toBe('100')
            expect(getChatVar('mood')).toBe('happy')
            expect(getGlobalChatVar('toggle_mode')).toBe('A')
            expect(getGlobalChatVar('toggle_only_b')).toBe('null')
            expect(getModules().map((m) => m.id)).toEqual(['mod-a'])

            expect(risuChatParser('{{char}}|{{user}}|{{getvar::hp}}|{{getglobalvar::toggle_mode}}|{{trigger_id}}|{{mainprompt}}|{{model}}|{{lastmessage}}|{{authornote}}|{{moduleenabled::nsA}}', {
                chara: charA,
            })).toBe('Ali|PersonaUserA|100|A|btn-a|MAIN_A|model-a|Hi from A1|Note A1|1')

            setChatVar('hp', '95')
        })

        // Mutation landed in Chat A1, NOT Chat B1 or Chat A2
        expect(chatA1.scriptstate.$hp).toBe('95')
        expect(charA.chats[1].scriptstate.$hp).toBe('20')
        expect(DBState.db.characters[0].chats[0].scriptstate.$hp).toBe('50')

        // Outside withSendContext, live selection (Bob) works normally
        selectedCharID.set(0) // after reverse(), index 0 is Bob
        expect(getUserName()).toBe('PersonaUserB')
        expect(getChatVar('hp')).toBe('50')
        expect(getGlobalChatVar('toggle_mode')).toBe('B')
        expect(risuChatParser('{{char}}|{{user}}|{{mainprompt}}', {})).toBe('Bob|PersonaUserB|MAIN_B')
    })
})
