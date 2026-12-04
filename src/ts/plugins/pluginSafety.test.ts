import { beforeEach, describe, expect, it, vi } from 'vitest'

const persisted = new Map<string, unknown>()

vi.mock('../parser/parser.svelte', () => ({
    hasher: async (bytes: Uint8Array) =>
        Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join(''),
}))

vi.mock('../storage/persistentKv', () => ({
    makeHashedStorageKey: async (prefix: string, key: string) => prefix + key,
    readPersistentJson: async (key: string) => persisted.get(key) ?? null,
    writePersistentJson: async (key: string, value: unknown) => {
        persisted.set(key, value)
    },
}))

const { checkCodeSafety } = await import('./pluginSafety')

describe('checkCodeSafety (V2.1 static sanitizer)', () => {
    beforeEach(() => {
        persisted.clear()
    })

    it('rewrites bare fetch and window.fetch safely without breaking property names', async () => {
        const result = await checkCodeSafety(`
            const a = fetch('https://example.com/a');
            const b = window.fetch('https://example.com/b');
            const c = helper.fetch('keep-method-name');
            const d = { fetch: 1 };
        `)

        expect(result.checkerVersion).toBe(5)
        expect(result.modifiedCode).toContain("safeFetch('https://example.com/a')")
        expect(result.modifiedCode).toContain("safeGlobalThis.fetch('https://example.com/b')")
        expect(result.modifiedCode).toContain("helper.fetch('keep-method-name')")
        expect(result.modifiedCode).toContain('fetch: 1')
    })

    it('flags forbidden network, storage, and dynamic eval globals', async () => {
        const cases: [string, string][] = [
            ['new XMLHttpRequest()', 'XMLHttpRequest'],
            ['new window.XMLHttpRequest()', 'XMLHttpRequest'],
            ['new WebSocket("wss://example.com")', 'WebSocket'],
            ['new window["WebSocket"]("wss://example.com")', 'WebSocket'],
            ['new EventSource("/events")', 'EventSource'],
            ['navigator.sendBeacon("/api/log", "x")', 'sendBeacon'],
            ['navigator["sendBeacon"]("/api/log", "x")', 'sendBeacon'],
            ['eval("1+1")', 'eval()'],
            ['new Function("return 1")', 'new Function()'],
        ]

        for (const [snippet, expectedText] of cases) {
            const res = await checkCodeSafety(snippet)
            expect(res.isSafe).toBe(false)
            expect(res.errors.some((e) => e.message.includes(expectedText))).toBe(true)
        }
    })
})
