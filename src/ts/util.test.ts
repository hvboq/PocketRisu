import { describe, expect, it, vi } from 'vitest'

// getPersonaPrompt() reads getDatabase() (-> DBState.db) and get(selectedCharID).
// Mock both sources so we can drive the chat's bindedPersona and the global
// personaPrompt independently. selectedCharID must be a real store so the
// module-under-test's `get(selectedCharID)` resolves.
// vi.mock factories are hoisted above imports, so the shared state they close
// over must be created with vi.hoisted().
const mocks = vi.hoisted(() => {
    const { writable } = require('svelte/store')
    return {
        selectedCharID: writable(0),
        dbRef: { db: {} as any },
        selIdState: { selId: -1 },
    }
})

vi.mock(import('./stores.svelte'), () => ({
    selectedCharID: mocks.selectedCharID,
    DBState: mocks.dbRef,
    selIdState: mocks.selIdState,
} as any))
vi.mock(import('./storage/database.svelte'), () => ({
    getDatabase: () => mocks.dbRef.db,
} as any))

import { getPersonaPrompt, getSuggestionHistory, parseSuggestionList, replacePlaceholders } from './util'
import type { Chat, Message, character } from './storage/database.svelte'

// Regression guard for the persona-prompt bind bug:
// when a chat has a bindedPersona, getPersonaPrompt() must return that
// persona's prompt — independently of the global DBState.db.personaPrompt.
// The prompt builder gates the personaPrompt block on this function's result,
// so if it fell back to the (empty) global value the block would be dropped.

function setup(opts: {
    globalPersonaPrompt: string
    bindedPersona?: string
    personas?: Array<{ id: string, personaPrompt: string }>
}) {
    mocks.selectedCharID.set(0)
    mocks.dbRef.db = {
        personaPrompt: opts.globalPersonaPrompt,
        personas: opts.personas ?? [],
        characters: [
            {
                chatPage: 0,
                chats: [
                    { bindedPersona: opts.bindedPersona ?? '' },
                ],
            },
        ],
    }
}

describe('getPersonaPrompt', () => {
    it('returns the global personaPrompt when no persona is bound', () => {
        setup({ globalPersonaPrompt: 'global prompt' })
        expect(getPersonaPrompt()).toBe('global prompt')
    })

    it('returns the bound persona prompt even when the global personaPrompt is empty', () => {
        // This is the regressing case: global empty, bound persona non-empty.
        setup({
            globalPersonaPrompt: '',
            bindedPersona: 'p1',
            personas: [{ id: 'p1', personaPrompt: 'bound prompt' }],
        })
        expect(getPersonaPrompt()).toBe('bound prompt')
    })

    it('prefers the bound persona prompt over the global one', () => {
        setup({
            globalPersonaPrompt: 'global prompt',
            bindedPersona: 'p1',
            personas: [{ id: 'p1', personaPrompt: 'bound prompt' }],
        })
        expect(getPersonaPrompt()).toBe('bound prompt')
    })

    it('falls back to the global prompt when bindedPersona id is not found', () => {
        setup({
            globalPersonaPrompt: 'global prompt',
            bindedPersona: 'missing',
            personas: [{ id: 'p1', personaPrompt: 'bound prompt' }],
        })
        expect(getPersonaPrompt()).toBe('global prompt')
    })

    it('returns empty string when global is empty and no persona is bound', () => {
        setup({ globalPersonaPrompt: '' })
        expect(getPersonaPrompt()).toBe('')
    })
})

describe('replacePlaceholders', () => {
    it('inserts character and bound persona names literally while removing template variables', () => {
        const targetChat = { bindedPersona: 'bound' } as Chat
        const targetCharacter = { name: 'Character $$ {{user}}' } as character
        mocks.dbRef.db = {
            username: 'Global user',
            characters: [],
            personas: [{ id: 'bound', name: 'Persona $& {{getvar::name}}' }],
        }

        const prompt = '<CHAR> talks with {{USER}}.{{getvar::hidden}}{{setvar::name::{{user}}}}'
        expect(replacePlaceholders(prompt, 'Fallback', targetCharacter, targetChat)).toBe(
            'Character $$ {{user}} talks with Persona $& {{getvar::name}}.',
        )
    })
})

describe('getSuggestionHistory', () => {
    const message = (data: string, flags: Partial<Message> = {}): Message => ({ role: 'char', data, ...flags })

    it('counts only the latest ten eligible messages', () => {
        const visible = Array.from({ length: 12 }, (_, index) => message('message ' + index))
        const history = [
            ...visible.slice(0, 8),
            message('disabled', { disabled: true }),
            message('comment', { isComment: true }),
            ...visible.slice(8),
        ]

        expect(getSuggestionHistory(history)).toEqual(visible.slice(-10))
    })

    it('stops at the most recent cutoff even when looking for the last reply', () => {
        const history = [
            message('older reply'),
            message('first cutoff', { disabled: 'allBefore' }),
            message('another older reply'),
            message('second cutoff', { disabled: 'allBefore' }),
            message('disabled', { disabled: true }),
            message('comment', { isComment: true }),
        ]

        expect(getSuggestionHistory(history, 1)).toEqual([])
        const newReply = message('visible reply')
        expect(getSuggestionHistory([...history, newReply])).toEqual([newReply])
    })
})

describe('parseSuggestionList', () => {
    it('reads indented, numbered, and bulleted options while keeping their text', () => {
        expect(parseSuggestionList([
            'Suggested answers:',
            '  - *First option*  ',
            '2) "Second option"',
            '    * Third option',
            '• Fourth option',
            '+ Fifth option',
            '-Compact legacy option',
        ].join('\r\n'))).toEqual([
            '*First option*', '"Second option"', 'Third option',
            'Fourth option', 'Fifth option', 'Compact legacy option',
        ])
    })

    it('skips empty bullets, thematic breaks, and prose', () => {
        expect(parseSuggestionList('- \n1.\n+ \n---\n- - -\n* * *\n___\nAn introduction.')).toEqual([])
    })

    it('accepts compact numbered options without interpreting decimals or versions as markers', () => {
        expect(parseSuggestionList([
            '  1.First option',
            '2)Second option',
            '3. 2 more things',
            '4.5 is a decimal',
            '3.2.1 is a version',
            '*Emphasized prose*',
            '6.',
        ].join('\n'))).toEqual(['First option', 'Second option', '2 more things'])
    })
})
