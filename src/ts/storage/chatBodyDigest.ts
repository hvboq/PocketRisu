const textEncoder = new TextEncoder()

const SHA256_K = new Uint32Array([
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
])

const SHA256_INIT = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
    0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
]

function rotr(value: number, bits: number): number {
    return (value >>> bits) | (value << (32 - bits))
}

export class StreamingSha256 {
    private readonly h = new Uint32Array(SHA256_INIT)
    private readonly w = new Uint32Array(64)
    private readonly block = new Uint8Array(64)
    private readonly blockView = new DataView(this.block.buffer)
    private readonly scratch = new Uint8Array(4096)
    private blockLen = 0
    private totalBytes = 0

    private compressBlock(data: Uint8Array, offset: number): void {
        const w = this.w
        const h = this.h
        for (let i = 0; i < 16; i++) {
            const o = offset + (i << 2)
            w[i] = ((data[o] << 24) | (data[o + 1] << 16) | (data[o + 2] << 8) | data[o + 3]) >>> 0
        }
        for (let i = 16; i < 64; i++) {
            const s0 = rotr(w[i - 15], 7) ^ rotr(w[i - 15], 18) ^ (w[i - 15] >>> 3)
            const s1 = rotr(w[i - 2], 17) ^ rotr(w[i - 2], 19) ^ (w[i - 2] >>> 10)
            w[i] = (w[i - 16] + s0 + w[i - 7] + s1) >>> 0
        }

        let a = h[0]
        let b = h[1]
        let c = h[2]
        let d = h[3]
        let e = h[4]
        let f = h[5]
        let g = h[6]
        let hh = h[7]

        for (let i = 0; i < 64; i++) {
            const S1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25)
            const ch = (e & f) ^ (~e & g)
            const temp1 = (hh + S1 + ch + SHA256_K[i] + w[i]) >>> 0
            const S0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22)
            const maj = (a & b) ^ (a & c) ^ (b & c)
            const temp2 = (S0 + maj) >>> 0

            hh = g
            g = f
            f = e
            e = (d + temp1) >>> 0
            d = c
            c = b
            b = a
            a = (temp1 + temp2) >>> 0
        }

        h[0] = (h[0] + a) >>> 0
        h[1] = (h[1] + b) >>> 0
        h[2] = (h[2] + c) >>> 0
        h[3] = (h[3] + d) >>> 0
        h[4] = (h[4] + e) >>> 0
        h[5] = (h[5] + f) >>> 0
        h[6] = (h[6] + g) >>> 0
        h[7] = (h[7] + hh) >>> 0
    }

    updateByte(byte: number): void {
        this.block[this.blockLen++] = byte
        this.totalBytes += 1
        if (this.blockLen === 64) {
            this.compressBlock(this.block, 0)
            this.blockLen = 0
        }
    }

    updateBytes(bytes: Uint8Array, len = bytes.length): void {
        if (len <= 0) return
        this.totalBytes += len
        let pos = 0
        if (this.blockLen > 0) {
            const take = Math.min(64 - this.blockLen, len)
            this.block.set(bytes.subarray(0, take), this.blockLen)
            this.blockLen += take
            pos += take
            if (this.blockLen === 64) {
                this.compressBlock(this.block, 0)
                this.blockLen = 0
            }
        }
        while (len - pos >= 64) {
            this.compressBlock(bytes, pos)
            pos += 64
        }
        if (pos < len) {
            this.block.set(bytes.subarray(pos, len), 0)
            this.blockLen = len - pos
        }
    }

    updateAscii(str: string): void {
        const len = str.length
        for (let i = 0; i < len; i++) {
            this.block[this.blockLen++] = str.charCodeAt(i)
            this.totalBytes += 1
            if (this.blockLen === 64) {
                this.compressBlock(this.block, 0)
                this.blockLen = 0
            }
        }
    }

    updateUtf8(str: string): void {
        const len = str.length
        if (len === 0) return
        let i = 0
        while (i < len) {
            const c = str.charCodeAt(i)
            if (c >= 0x80) break
            this.block[this.blockLen++] = c
            this.totalBytes += 1
            if (this.blockLen === 64) {
                this.compressBlock(this.block, 0)
                this.blockLen = 0
            }
            i++
        }
        if (i === len) return

        let src = i === 0 ? str : str.slice(i)
        while (src.length > 0) {
            const { read, written } = textEncoder.encodeInto(src, this.scratch)
            if (written > 0) {
                this.updateBytes(this.scratch, written)
            }
            if (read === 0) {
                const fallback = textEncoder.encode(src)
                this.updateBytes(fallback, fallback.length)
                break
            }
            if (read >= src.length) break
            src = src.slice(read)
        }
    }

    digestHex(): string {
        this.block[this.blockLen++] = 0x80
        if (this.blockLen > 56) {
            this.block.fill(0, this.blockLen, 64)
            this.compressBlock(this.block, 0)
            this.blockLen = 0
        }
        this.block.fill(0, this.blockLen, 56)
        const bitLenHi = Math.floor(this.totalBytes / 0x20000000)
        const bitLenLo = ((this.totalBytes & 0x1fffffff) * 8) >>> 0
        this.blockView.setUint32(56, bitLenHi, false)
        this.blockView.setUint32(60, bitLenLo, false)
        this.compressBlock(this.block, 0)
        this.blockLen = 0

        let hex = ''
        for (let i = 0; i < 8; i++) {
            hex += this.h[i].toString(16).padStart(8, '0')
        }
        return hex
    }
}

export function sha256Hex(input: string): string {
    const hasher = new StreamingSha256()
    hasher.updateUtf8(input)
    return hasher.digestHex()
}

export function compareUtf8Keys(a: string, b: string): number {
    if (a === b) return 0
    const len = Math.min(a.length, b.length)
    for (let i = 0; i < len; i++) {
        const ca = a.charCodeAt(i)
        const cb = b.charCodeAt(i)
        if (ca >= 0xD800 || cb >= 0xD800) {
            const ba = textEncoder.encode(a)
            const bb = textEncoder.encode(b)
            const blen = Math.min(ba.length, bb.length)
            for (let j = 0; j < blen; j++) {
                if (ba[j] !== bb[j]) return ba[j] - bb[j]
            }
            return ba.length - bb.length
        }
        if (ca !== cb) return ca - cb
    }
    return a.length - b.length
}

const SKIPPED_CHAT_STUB_KEYS = new Set(['_stub', 'name', 'lastDate', 'folderId', 'modules'])

export function feedCanonicalValue(hasher: StreamingSha256, value: unknown, skipStubKeys: boolean): void {
    if (value === null || value === undefined) {
        hasher.updateAscii('null')
        return
    }
    const type = typeof value
    if (type === 'boolean') {
        hasher.updateAscii(value ? 'true' : 'false')
        return
    }
    if (type === 'number') {
        if (!Number.isFinite(value as number)) {
            hasher.updateAscii('null')
        } else if (Object.is(value, -0)) {
            hasher.updateByte(0x30)
        } else {
            hasher.updateAscii(JSON.stringify(value))
        }
        return
    }
    if (type === 'string') {
        hasher.updateUtf8(JSON.stringify(value))
        return
    }
    if (type !== 'object') {
        hasher.updateAscii('null')
        return
    }
    if (value instanceof Date) {
        hasher.updateAscii(JSON.stringify(value.toISOString()))
        return
    }
    if (value instanceof RegExp || value instanceof Error) {
        hasher.updateAscii('{}')
        return
    }
    if (Array.isArray(value)) {
        hasher.updateByte(0x5b) // '['
        for (let i = 0; i < value.length; i++) {
            if (i > 0) hasher.updateByte(0x2c) // ','
            feedCanonicalValue(hasher, value[i], false)
        }
        hasher.updateByte(0x5d) // ']'
        return
    }
    const obj = value as Record<string, unknown>
    const rawKeys = Object.keys(obj)
    const keys: string[] = []
    for (let i = 0; i < rawKeys.length; i++) {
        const k = rawKeys[i]
        if (skipStubKeys && SKIPPED_CHAT_STUB_KEYS.has(k)) continue
        const prop = k === '__proto__' ? Object.getOwnPropertyDescriptor(obj, k)?.value : obj[k]
        if (prop === undefined) continue
        const t = typeof prop
        if (t === 'function' || t === 'symbol' || t === 'bigint') continue
        keys.push(k)
    }
    keys.sort(compareUtf8Keys)
    hasher.updateByte(0x7b) // '{'
    for (let i = 0; i < keys.length; i++) {
        if (i > 0) hasher.updateByte(0x2c) // ','
        const k = keys[i]
        const prop = k === '__proto__' ? Object.getOwnPropertyDescriptor(obj, k)?.value : obj[k]
        hasher.updateUtf8(JSON.stringify(k))
        hasher.updateByte(0x3a) // ':'
        feedCanonicalValue(hasher, prop, false)
    }
    hasher.updateByte(0x7d) // '}'
}

function canonicalizeValue(value: unknown, skipStubKeys: boolean): string {
    if (value === null || value === undefined) return 'null'
    if (typeof value === 'boolean') return value ? 'true' : 'false'
    if (typeof value === 'number') {
        if (!Number.isFinite(value)) return 'null'
        return Object.is(value, -0) ? '0' : JSON.stringify(value)
    }
    if (typeof value === 'string') return JSON.stringify(value)
    if (typeof value !== 'object') return 'null'
    if (value instanceof Date) return JSON.stringify(value.toISOString())
    if (value instanceof RegExp || value instanceof Error) return '{}'
    if (Array.isArray(value)) {
        return `[${value.map((item) => canonicalizeValue(item, false)).join(',')}]`
    }
    const obj = value as Record<string, unknown>
    const keys = Object.keys(obj).filter((k) => {
        if (skipStubKeys && SKIPPED_CHAT_STUB_KEYS.has(k)) return false
        const prop = k === '__proto__' ? Object.getOwnPropertyDescriptor(obj, k)?.value : obj[k]
        if (prop === undefined) return false
        const t = typeof prop
        return t !== 'function' && t !== 'symbol' && t !== 'bigint'
    })
    keys.sort(compareUtf8Keys)
    return `{${keys.map((k) => {
        const prop = k === '__proto__' ? Object.getOwnPropertyDescriptor(obj, k)?.value : obj[k]
        return `${JSON.stringify(k)}:${canonicalizeValue(prop, false)}`
    }).join(',')}}`
}

export function canonicalChatBodyJson(chat: unknown): string {
    return canonicalizeValue(chat, Boolean(chat && typeof chat === 'object' && !Array.isArray(chat)))
}

export function computeClientChatBodyDigest(chat: unknown): string {
    const hasher = new StreamingSha256()
    feedCanonicalValue(hasher, chat, Boolean(chat && typeof chat === 'object' && !Array.isArray(chat)))
    return `v2:${hasher.digestHex()}`
}

const syncedChatBodyDigests = new Map<string, string>()

function chatDigestKey(chaId: string, chatId: string): string {
    return `${chaId}\0${chatId}`
}

export function recordSyncedChatBody(chaId: string, chatId: string, chat: unknown): string | null {
    if (!chaId || !chatId || !chat || typeof chat !== 'object') return null
    const raw = chat as { _stub?: boolean; _placeholder?: boolean; message?: unknown }
    if (raw._placeholder === true) return null
    if (raw._stub === true && !Array.isArray(raw.message)) return null
    const digest = computeClientChatBodyDigest(chat)
    syncedChatBodyDigests.set(chatDigestKey(chaId, chatId), digest)
    return digest
}

export function recordSyncedChatBodyDigest(chaId: string, chatId: string, digest: string): void {
    if (!chaId || !chatId || !digest) return
    syncedChatBodyDigests.set(chatDigestKey(chaId, chatId), digest)
}

export function getSyncedChatBodyDigest(chaId: string, chatId: string): string | undefined {
    if (!chaId || !chatId) return undefined
    return syncedChatBodyDigests.get(chatDigestKey(chaId, chatId))
}

export function clearSyncedChatBodyDigest(chaId: string, chatId: string): void {
    if (!chaId || !chatId) return
    syncedChatBodyDigests.delete(chatDigestKey(chaId, chatId))
}

export function getSyncedChatBodyDigestsSnapshot(): ReadonlyMap<string, string> {
    return new Map(syncedChatBodyDigests)
}

export function resetSyncedChatBodyDigests(): void {
    syncedChatBodyDigests.clear()
}

export interface ChatStubMetadataSnapshot {
    hasName: boolean
    name: unknown
    hasLastDate: boolean
    lastDate: unknown
    hasFolderId: boolean
    folderId: unknown
    hasModules: boolean
    modules: unknown
}

export function captureChatStubMetadata(chat: any): ChatStubMetadataSnapshot {
    return {
        hasName: Boolean(chat && 'name' in chat),
        name: chat?.name,
        hasLastDate: Boolean(chat && 'lastDate' in chat),
        lastDate: chat?.lastDate,
        hasFolderId: Boolean(chat && 'folderId' in chat),
        folderId: chat?.folderId,
        hasModules: Boolean(chat && 'modules' in chat),
        modules: Array.isArray(chat?.modules) ? [...chat.modules] : chat?.modules,
    }
}

export function chatStubMetadataEqual(a: ChatStubMetadataSnapshot, chat: any): boolean {
    const b = captureChatStubMetadata(chat)
    if (a.hasName !== b.hasName || a.name !== b.name) return false
    if (a.hasLastDate !== b.hasLastDate || a.lastDate !== b.lastDate) return false
    if (a.hasFolderId !== b.hasFolderId || a.folderId !== b.folderId) return false
    if (a.hasModules !== b.hasModules) return false
    if (Array.isArray(a.modules) && Array.isArray(b.modules)) {
        return a.modules.length === b.modules.length && a.modules.every((v, i) => v === b.modules[i])
    }
    return a.modules === b.modules
}

export function preserveChatStubMetadata(
    capturedBeforeFetch: ChatStubMetadataSnapshot | null,
    liveChat: any,
    targetChat: any,
): void {
    if (!liveChat || !targetChat) return
    const live = captureChatStubMetadata(liveChat)
    const nameChanged = !capturedBeforeFetch
        || capturedBeforeFetch.hasName !== live.hasName
        || capturedBeforeFetch.name !== live.name
    if (nameChanged) {
        if (live.hasName && live.name !== undefined) {
            targetChat.name = live.name
        } else if (capturedBeforeFetch) {
            targetChat.name = ''
        }
    } else if (live.hasName && live.name !== undefined) {
        targetChat.name = live.name
    }

    const fields: Array<{
        field: 'lastDate' | 'folderId' | 'modules'
        has: (s: ChatStubMetadataSnapshot) => boolean
        val: (s: ChatStubMetadataSnapshot) => unknown
        equal: (a: ChatStubMetadataSnapshot, b: ChatStubMetadataSnapshot) => boolean
    }> = [
        {
            field: 'lastDate',
            has: (s) => s.hasLastDate,
            val: (s) => s.lastDate,
            equal: (a, b) => a.hasLastDate === b.hasLastDate && a.lastDate === b.lastDate,
        },
        {
            field: 'folderId',
            has: (s) => s.hasFolderId,
            val: (s) => s.folderId,
            equal: (a, b) => a.hasFolderId === b.hasFolderId && a.folderId === b.folderId,
        },
        {
            field: 'modules',
            has: (s) => s.hasModules,
            val: (s) => s.modules,
            equal: (a, b) => {
                if (a.hasModules !== b.hasModules) return false
                if (Array.isArray(a.modules) && Array.isArray(b.modules)) {
                    return a.modules.length === b.modules.length && a.modules.every((v, i) => v === b.modules[i])
                }
                return a.modules === b.modules
            },
        },
    ]

    for (const f of fields) {
        const changedDuringFetch = capturedBeforeFetch !== null && !f.equal(capturedBeforeFetch, live)
        if (f.has(live)) {
            const v = f.val(live)
            if (v !== undefined) {
                targetChat[f.field] = Array.isArray(v) ? [...v] : v
            } else if (changedDuringFetch || f.field in targetChat) {
                // Explicit null preserves key presence so chatToStub and server merge clear stale values.
                targetChat[f.field] = null
            }
        } else if (changedDuringFetch) {
            targetChat[f.field] = null
        }
    }
}
