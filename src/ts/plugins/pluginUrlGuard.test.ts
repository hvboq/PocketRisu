import { describe, expect, it } from 'vitest'
import { assertPluginUrlAllowed } from './pluginUrlGuard'

const APP_HREF = 'http://127.0.0.1:31234/chat'

describe('assertPluginUrlAllowed', () => {
    it('blocks relative URLs, protocol-relative URLs, and non-HTTP schemes', () => {
        for (const bad of [
            '/__desktop/setup',
            '/__desktop/api/config',
            '/__client/download',
            '/api/test_auth',
            '//evil.example/api',
            'file:///etc/passwd',
            'javascript:alert(1)',
            'data:text/plain,hello',
            'blob:http://127.0.0.1:31234/123',
            '',
        ]) {
            expect(() => assertPluginUrlAllowed(bad, APP_HREF)).toThrow()
        }
    })

    it('blocks same-origin URLs and loopback aliases targeting the app port', () => {
        for (const alias of [
            'http://127.0.0.1:31234/api/test_auth',
            'http://localhost:31234/api/test_auth',
            'http://sub.localhost:31234/api/test_auth',
            'http://127.0.0.2:31234/api/test_auth',
            'http://0.0.0.0:31234/api/test_auth',
            'http://[::]:31234/api/test_auth',
            'http://[::1]:31234/api/test_auth',
            'http://[::ffff:127.0.0.1]:31234/api/test_auth',
        ]) {
            expect(() => assertPluginUrlAllowed(alias, APP_HREF)).toThrow()
        }
    })

    it('blocks /__desktop paths on any host or port', () => {
        expect(() =>
            assertPluginUrlAllowed('http://127.0.0.1:54321/__desktop/setup', APP_HREF),
        ).toThrow()
        expect(() =>
            assertPluginUrlAllowed('http://127.0.0.1:54321/__desktop/api/status', APP_HREF),
        ).toThrow()
        expect(() =>
            assertPluginUrlAllowed('https://example.com/__desktop/setup', APP_HREF),
        ).toThrow()
    })

    it('blocks /__client paths on any host or port', () => {
        expect(() =>
            assertPluginUrlAllowed('http://127.0.0.1:54321/__client/download', APP_HREF),
        ).toThrow()
        expect(() =>
            assertPluginUrlAllowed('https://example.com/__client/download/123', APP_HREF),
        ).toThrow()
    })

    it('blocks blacklisted domains and their subdomains', () => {
        expect(() => assertPluginUrlAllowed('https://risuai.xyz/api', APP_HREF)).toThrow()
        expect(() => assertPluginUrlAllowed('https://sv.risuai.net/test', APP_HREF)).toThrow()
        expect(() => assertPluginUrlAllowed('https://account.sionyw.com/token', APP_HREF)).toThrow()
    })

    it('allows external HTTPS APIs and distinct local model servers', () => {
        expect(assertPluginUrlAllowed('https://api.openai.com/v1/chat/completions', APP_HREF).hostname)
            .toBe('api.openai.com')
        expect(assertPluginUrlAllowed('http://127.0.0.1:11434/api/chat', APP_HREF).port)
            .toBe('11434')
        expect(assertPluginUrlAllowed('http://sub.localhost:11434/api/chat', APP_HREF).hostname)
            .toBe('sub.localhost')
        expect(assertPluginUrlAllowed('http://localhost:5001/api/v1/generate', APP_HREF).hostname)
            .toBe('localhost')
    })
})
