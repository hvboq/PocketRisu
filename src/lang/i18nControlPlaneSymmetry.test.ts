import { describe, expect, it } from 'vitest'
import { languageEnglish } from './en'
import { languageKorean } from './ko'
import { defaultHotkeys } from 'src/ts/defaulthotkeys'

function extractPlaceholders(value: string): string[] {
    const matches = value.match(/\{[a-zA-Z0-9_]+\}/g) ?? []
    return [...new Set(matches)].sort()
}

describe('EN/KO control plane & accessibility i18n symmetry', () => {
    it('has identical key sets and placeholder tokens in requestStatus', () => {
        const enKeys = Object.keys(languageEnglish.requestStatus).sort()
        const koKeys = Object.keys(languageKorean.requestStatus ?? {}).sort()
        expect(koKeys).toEqual(enKeys)

        for (const key of enKeys) {
            const enVal = (languageEnglish.requestStatus as Record<string, string>)[key]
            const koVal = (languageKorean.requestStatus as Record<string, string>)[key]
            expect(typeof enVal).toBe('string')
            expect(typeof koVal).toBe('string')
            expect(enVal.trim().length, `en.requestStatus.${key}`).toBeGreaterThan(0)
            expect(koVal.trim().length, `ko.requestStatus.${key}`).toBeGreaterThan(0)
            expect(extractPlaceholders(koVal), `placeholder mismatch for requestStatus.${key}`)
                .toEqual(extractPlaceholders(enVal))
        }
    })

    it('has identical key sets in hotkeyDesc and covers every default hotkey action', () => {
        const enKeys = Object.keys(languageEnglish.hotkeyDesc).sort()
        const koKeys = Object.keys(languageKorean.hotkeyDesc ?? {}).sort()
        expect(koKeys).toEqual(enKeys)

        for (const key of enKeys) {
            const enVal = (languageEnglish.hotkeyDesc as Record<string, string>)[key]
            const koVal = (languageKorean.hotkeyDesc as Record<string, string>)[key]
            expect(enVal.trim().length, `en.hotkeyDesc.${key}`).toBeGreaterThan(0)
            expect(koVal.trim().length, `ko.hotkeyDesc.${key}`).toBeGreaterThan(0)
        }

        for (const hotkey of defaultHotkeys) {
            expect((languageEnglish.hotkeyDesc as Record<string, string>)[hotkey.action], `en missing ${hotkey.action}`).toBeTruthy()
            expect((languageKorean.hotkeyDesc as Record<string, string>)[hotkey.action], `ko missing ${hotkey.action}`).toBeTruthy()
        }
    })

    it('has identical a11y* key sets and placeholder tokens', () => {
        const enA11y = Object.keys(languageEnglish).filter((k) => k.startsWith('a11y')).sort()
        const koA11y = Object.keys(languageKorean).filter((k) => k.startsWith('a11y')).sort()
        expect(enA11y.length).toBeGreaterThanOrEqual(12)
        expect(koA11y).toEqual(enA11y)

        for (const key of enA11y) {
            const enVal = (languageEnglish as Record<string, unknown>)[key] as string
            const koVal = (languageKorean as Record<string, unknown>)[key] as string
            expect(typeof enVal).toBe('string')
            expect(typeof koVal).toBe('string')
            expect(enVal.trim().length, `en.${key}`).toBeGreaterThan(0)
            expect(koVal.trim().length, `ko.${key}`).toBeGreaterThan(0)
            expect(extractPlaceholders(koVal), `placeholder mismatch for ${key}`)
                .toEqual(extractPlaceholders(enVal))
        }
    })
})
