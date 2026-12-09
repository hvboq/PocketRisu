import { createHash } from 'node:crypto'
import { describe, expect, test } from 'vitest'
import {
    StreamingSha256,
    canonicalChatBodyJson,
    compareUtf8Keys,
    computeClientChatBodyDigest,
    feedCanonicalValue,
    sha256Hex,
} from './chatBodyDigest'

const encoder = new TextEncoder()

function referenceCompareUtf8(a: string, b: string): number {
    if (a === b) return 0
    const ba = encoder.encode(a)
    const bb = encoder.encode(b)
    const len = Math.min(ba.length, bb.length)
    for (let i = 0; i < len; i++) {
        if (ba[i] !== bb[i]) return ba[i] - bb[i]
    }
    return ba.length - bb.length
}

function nodeSha256Hex(input: string): string {
    return createHash('sha256').update(encoder.encode(input)).digest('hex')
}

function makeRng(seed: number) {
    let s = seed >>> 0
    return () => {
        s = (Math.imul(1664525, s) + 1013904223) >>> 0
        return s / 0x100000000
    }
}

const KEY_POOL = [
    'a', 'b', '10', '2', '_stub', 'name', 'lastDate', 'folderId', 'modules',
    '__proto__', '__proto_', 'id', 'message', 'note', 'scriptstate',
    '안녕', '세상', '日本語', '中文', 'Ελληνικά', 'Кириллица',
    '😀', '🚀🔥', '👩‍👩‍👧‍👦', '\uE000', '\uF8FF', '\uFFFD', '\uFFFF',
    '\uD7FF', '\uD800', '\uDC00', '\uD83D', 'a\uD800b', 'a\uE000b', 'a😀b', 'a\uD7FFb',
]

function randomString(rng: () => number, maxLen = 24): string {
    const len = Math.floor(rng() * maxLen)
    let out = ''
    for (let i = 0; i < len; i++) {
        const pick = rng()
        if (pick < 0.35) {
            out += String.fromCharCode(32 + Math.floor(rng() * 95))
        } else if (pick < 0.55) {
            out += String.fromCharCode(0xAC00 + Math.floor(rng() * 1000)) // Hangul
        } else if (pick < 0.7) {
            out += '😀🚀🌸🎉'[Math.floor(rng() * 4) * 2] ? ['😀', '🚀', '🌸', '🎉'][Math.floor(rng() * 4)] : '😀'
        } else if (pick < 0.8) {
            out += String.fromCharCode(0xE000 + Math.floor(rng() * 0x1fff)) // PUA / high BMP
        } else if (pick < 0.9) {
            out += ['\uD800', '\uDBFF', '\uDC00', '\uDFFF'][Math.floor(rng() * 4)] // lone surrogate
        } else {
            out += ['\\', '"', '\n', '\r', '\t', '\u0000', '\u2028', '\u2029'][Math.floor(rng() * 8)]
        }
    }
    return out
}

function randomValue(rng: () => number, depth = 0): unknown {
    const r = rng()
    if (depth >= 3) {
        if (r < 0.2) return null
        if (r < 0.3) return undefined
        if (r < 0.45) return rng() < 0.5
        if (r < 0.6) return [0, -0, NaN, Infinity, -Infinity, 1e-7, -42.5, 9007199254740992][Math.floor(rng() * 8)]
        return randomString(rng, 20)
    }
    if (r < 0.08) return null
    if (r < 0.14) return undefined
    if (r < 0.22) return rng() < 0.5
    if (r < 0.34) return [0, -0, NaN, Infinity, -Infinity, 1e-7, 42, -1.25][Math.floor(rng() * 8)]
    if (r < 0.48) return randomString(rng, 32)
    if (r < 0.54) return new Date(1700000000000 + Math.floor(rng() * 1e9))
    if (r < 0.58) return /abc/gi
    if (r < 0.62) return new Error('boom')
    if (r < 0.68) {
        const len = Math.floor(rng() * 16)
        const bytes = new Uint8Array(len)
        for (let i = 0; i < len; i++) bytes[i] = Math.floor(rng() * 256)
        return bytes
    }
    if (r < 0.82) {
        const len = Math.floor(rng() * 5)
        return Array.from({ length: len }, () => randomValue(rng, depth + 1))
    }
    const obj: Record<string, unknown> = {}
    const count = Math.floor(rng() * 7)
    for (let i = 0; i < count; i++) {
        const k = rng() < 0.7 ? KEY_POOL[Math.floor(rng() * KEY_POOL.length)] : randomString(rng, 10)
        const val = rng() < 0.08 ? (() => {}) : randomValue(rng, depth + 1)
        Object.defineProperty(obj, k, {
            value: val,
            writable: true,
            enumerable: true,
            configurable: true,
        })
    }
    return obj
}

describe('chatBodyDigest — BMP compareUtf8Keys & StreamingSha256', () => {
    test('compareUtf8Keys matches exact TextEncoder UTF-8 byte order across all pairs', () => {
        const samples = [
            ...KEY_POOL,
            '',
            'a',
            'aa',
            '\u007f',
            '\u0080',
            '\u07ff',
            '\u0800',
            '\ud7ff',
            '\ud800',
            '\udbff',
            '\udc00',
            '\udfff',
            '\ue000',
            '\uffff',
            '\ud800\udc00',
            '\udbff\udfff',
            'prefix\uE000',
            'prefix\uD83D\uDE00',
            'prefix\uD800',
            'prefix',
        ]
        for (const a of samples) {
            for (const b of samples) {
                expect(Math.sign(compareUtf8Keys(a, b))).toBe(Math.sign(referenceCompareUtf8(a, b)))
            }
        }
    })

    test('StreamingSha256 handles 4KB chunk boundaries across surrogate pairs, Hangul, and lone surrogates', () => {
        // Construct strings whose multi-byte sequences straddle 4094/4095/4096/4097 byte boundaries
        for (const pad of [4092, 4093, 4094, 4095, 4096, 4097, 8190, 8191, 8192]) {
            const cases = [
                'a'.repeat(pad) + '😀🚀🎉' + 'b'.repeat(100),
                'a'.repeat(pad) + '한글테스트' + '😀'.repeat(2000),
                'a'.repeat(pad) + '\uD800\uDC00\uD800x\uDC00y' + 'c'.repeat(50),
                '😀'.repeat(1024) + 'a'.repeat(pad % 7) + '🔥'.repeat(1024),
            ]
            for (const s of cases) {
                const expected = nodeSha256Hex(s)
                expect(sha256Hex(s)).toBe(expected)
                const h = new StreamingSha256()
                h.updateUtf8(s)
                expect(h.digestHex()).toBe(expected)
            }
        }
    })

    test('500-case differential fuzzing: StreamingSha256 + feedCanonicalValue === v2:sha256Hex(canonicalChatBodyJson)', () => {
        const rng = makeRng(0x20260418)
        for (let i = 0; i < 500; i++) {
            const obj = randomValue(rng, 0)
            const canonical = canonicalChatBodyJson(obj)
            const expected = `v2:${nodeSha256Hex(canonical)}`
            expect(computeClientChatBodyDigest(obj)).toBe(expected)
            expect(`v2:${sha256Hex(canonical)}`).toBe(expected)

            const h = new StreamingSha256()
            feedCanonicalValue(h, obj, Boolean(obj && typeof obj === 'object' && !Array.isArray(obj)))
            expect(`v2:${h.digestHex()}`).toBe(expected)
        }
    })

    test('preserves exact stub-key exclusion and own __proto__ handling', () => {
        const base = JSON.parse('{"id":"c1","message":[{"role":"user","data":"hi"}],"scriptstate":{"__proto__":"own"}}')
        const withStubs = {
            ...base,
            _stub: true,
            name: 'Ignored',
            lastDate: 999999,
            folderId: 'f1',
            modules: ['m1'],
        }
        expect(computeClientChatBodyDigest(withStubs)).toBe(computeClientChatBodyDigest(base))
        expect(canonicalChatBodyJson(withStubs)).toBe(canonicalChatBodyJson(base))
    })
})
