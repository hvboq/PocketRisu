import { describe, expect, test } from 'vitest'
import { mergeServerDbWithTrackedLocalChanges, withTrackedCharacters, hasAmbiguousCharacterIds } from './rebaseMerge'
import { computeClientChatBodyDigest } from './chatBodyDigest'

const clone = <T,>(value: T): T => structuredClone(value)
const passChats = (chats: any[]) => chats
const chr = (chaId: string, fields: Record<string, any> = {}) => ({ chaId, name: chaId.toUpperCase(), chats: [], ...fields })
const toSave = (over: Partial<{ character: string[]; chat: [string, string][]; botPreset: boolean; modules: boolean; plugins: boolean }> = {}) => ({
    character: [], chat: [], root: false, botPreset: false, modules: false, plugins: false, pluginCustomStorage: false, ...over,
})

describe('mergeServerDbWithTrackedLocalChanges', () => {
    test('root keys come from local, characters/presets/modules from the server unless tracked', () => {
        const server = { username: 'server', personaPrompt: 'server', botPresets: [{ id: 'sp' }], modules: [{ id: 'sm' }], characters: [chr('a', { desc: 'server' }), chr('b')] } as any
        const local = { username: 'local', personaPrompt: 'local', botPresets: [{ id: 'lp' }], modules: [{ id: 'lm' }], characters: [chr('a', { desc: 'local' }), chr('b')] } as any

        const { mergedDb, skippedArchivedCharIds } = mergeServerDbWithTrackedLocalChanges(server, local, toSave() as any, clone, passChats)
        expect(mergedDb.username).toBe('local')
        expect(mergedDb.botPresets).toEqual([{ id: 'sp' }])
        expect(mergedDb.modules).toEqual([{ id: 'sm' }])
        expect(mergedDb.characters[0].desc).toBe('server')
        expect(skippedArchivedCharIds).toEqual([])
        // Inputs are not mutated.
        expect(server.username).toBe('server')
        expect(local.characters[0].desc).toBe('local')
    })

    test('with a baseline, only root keys this client changed come from local; the rest keep the server value', () => {
        // Device A changed `username` on the server; this device changed
        // `personaPrompt` locally and never touched `username`.
        const baseline = { username: 'old', personaPrompt: 'old', characterOrder: ['a'], characters: [] } as any
        const server = { username: 'from-A', personaPrompt: 'old', characterOrder: ['a', 'b'], characters: [] } as any
        const local = { username: 'old', personaPrompt: 'mine', characterOrder: ['a'], characters: [] } as any
        const { mergedDb } = mergeServerDbWithTrackedLocalChanges(server, local, toSave() as any, clone, passChats, new Set(), baseline)
        expect(mergedDb.username).toBe('from-A')
        expect(mergedDb.personaPrompt).toBe('mine')
        expect(mergedDb.characterOrder).toEqual(['a', 'b'])
        // A key absent from both baseline and local keeps the server value.
        const { mergedDb: m2 } = mergeServerDbWithTrackedLocalChanges({ theme: 'srv', characters: [] } as any, { characters: [] } as any, toSave() as any, clone, passChats, new Set(), { characters: [] } as any)
        expect((m2 as any).theme).toBe('srv')
    })

    test('tracked characters overlay the server copy, are appended when new, and removed when gone locally', () => {
        const server = { characters: [chr('a', { desc: 'server' }), chr('gone')] } as any
        const local = { characters: [chr('a', { desc: 'local' }), chr('new')] } as any
        const { mergedDb } = mergeServerDbWithTrackedLocalChanges(server, local, toSave({ character: ["a", "new", "gone"] }) as any, clone, passChats)
        expect(mergedDb.characters.map((c: any) => [c.chaId, c.desc])).toEqual([['a', 'local'], ['new', undefined]])
    })

    test('tracked chats mark their character as tracked; presets and modules follow their flags', () => {
        const server = { botPresets: [{ id: 'sp' }], botPresetsId: 1, modules: [{ id: 'sm' }], characters: [chr('a', { desc: 'server' })] } as any
        const local = { botPresets: [{ id: 'lp' }], botPresetsId: 2, modules: [{ id: 'lm' }], characters: [chr('a', { desc: 'local' })] } as any
        const { mergedDb } = mergeServerDbWithTrackedLocalChanges(server, local, toSave({ chat: [['a', 'chat-1']], botPreset: true, modules: true }) as any, clone, passChats)
        expect(mergedDb.characters[0].desc).toBe('local')
        expect(mergedDb.botPresets).toEqual([{ id: 'lp' }])
        expect(mergedDb.botPresetsId).toBe(2)
        expect(mergedDb.modules).toEqual([{ id: 'lm' }])
    })

    test('a tracked character the server has deactivated is not put back and is reported', () => {
        const server = { characters: [chr('a')], nodeOnlyArchivedCharacters: [{ chaId: 'b', name: 'B' }] } as any
        const local = { characters: [chr('a'), chr('b', { desc: 'edited here' })] } as any
        const { mergedDb, skippedArchivedCharIds } = mergeServerDbWithTrackedLocalChanges(server, local, toSave({ character: ['b'], chat: [['b', 'chat-1']] }) as any, clone, passChats)
        expect(mergedDb.characters.map((c: any) => c.chaId)).toEqual(['a'])
        expect(mergedDb.nodeOnlyArchivedCharacters).toEqual([{ chaId: 'b', name: 'B' }])
        expect(skippedArchivedCharIds).toEqual(['b'])
    })

    test('an untracked local copy of a deactivated character is simply dropped, without a report', () => {
        const server = { characters: [chr('a')], nodeOnlyArchivedCharacters: [{ chaId: 'b' }] } as any
        const local = { characters: [chr('a'), chr('b')] } as any
        const { mergedDb, skippedArchivedCharIds } = mergeServerDbWithTrackedLocalChanges(server, local, toSave() as any, clone, passChats)
        expect(mergedDb.characters.map((c: any) => c.chaId)).toEqual(['a'])
        expect(skippedArchivedCharIds).toEqual([])
    })
    test("chats of server-sourced characters go through convertChats; overlaid local ones do not", () => {
        const server = { characters: [chr("a", { chats: [{ id: "s", _stub: true }] }), chr("b", { chats: [{ id: "t", _stub: true }] })] } as any
        const local = { characters: [chr("a", { chats: [{ id: "s", message: [] }] })] } as any
        const convert = (chats: any[]) => chats.map((c) => ({ ...c, _stub: undefined, _placeholder: true }))
        const { mergedDb } = mergeServerDbWithTrackedLocalChanges(server, local, toSave({ character: ["a"] }) as any, clone, convert)
        expect(mergedDb.characters[0].chats[0]).toEqual({ id: "s", message: [] })
        expect(mergedDb.characters[1].chats[0]).toMatchObject({ id: "t", _placeholder: true })
        expect(server.characters[1].chats[0]).toEqual({ id: "t", _stub: true })
    })
})

describe('withTrackedCharacters', () => {
    test('unions new chaIds into the tracked list and returns the same object when nothing is new', () => {
        const base = toSave({ character: ['a'] }) as any
        expect(withTrackedCharacters(base, [])).toBe(base)
        expect(withTrackedCharacters(base, ['a'])).toBe(base)
        const widened = withTrackedCharacters(base, ['b', 'a', 'b', ''])
        expect(widened.character).toEqual(['a', 'b'])
        expect(base.character).toEqual(['a'])
    })
})

describe('mergeServerDbWithTrackedLocalChanges — pending chats', () => {
    // A trigger result landed in chat a1 of character a (not open) while a
    // save of b was in flight, so a1 waits in the tracker, outside `toSave`.
    const convert = (chats: any[]) => chats.map((c) => ({ ...c, _stub: undefined, _placeholder: true }))
    const merge = (server: any, local: any, pendingChats: [string, string][], save = toSave({ character: ['b'] })) =>
        mergeServerDbWithTrackedLocalChanges(server, local, save as any, clone, convert, new Set(), null, (v) => v, pendingChats)
    const find = (db: any, chaId: string) => db.characters.find((c: any) => c.chaId === chaId)

    test('only the queued chat comes from local; the rest of the character keeps the server copy', () => {
        // Another device meanwhile edited a's description and added chat a2.
        const server = { characters: [chr('a', { desc: 'server', chats: [{ id: 'a1', _stub: true }, { id: 'a2', _stub: true }] }), chr('b')] } as any
        const local = { characters: [chr('a', { desc: 'old', chats: [{ id: 'a1', message: [{ data: 'result' }] }] }), chr('b')] } as any

        const { mergedDb, skippedArchivedCharIds } = merge(server, local, [['a', 'a1']])
        const a = find(mergedDb, 'a')
        expect(a.desc).toBe('server')
        expect(a.chats[0]).toEqual({ id: 'a1', message: [{ data: 'result' }] })
        expect(a.chats[1]).toMatchObject({ id: 'a2', _placeholder: true })
        expect(skippedArchivedCharIds).toEqual([])
        expect(server.characters[0].chats[0]).toEqual({ id: 'a1', _stub: true })
        expect(local.characters[0].chats[0].message).toEqual([{ data: 'result' }])
    })

    test('a queued chat missing on the server is appended; a character missing there is kept whole', () => {
        const server = { characters: [chr('a', { chats: [{ id: 'a2', _stub: true }] }), chr('b')] } as any
        const local = { characters: [chr('a', { chats: [{ id: 'a1', message: [] }] }), chr('b'), chr('n', { desc: 'new', chats: [{ id: 'n1', message: [] }] })] } as any

        const { mergedDb } = merge(server, local, [['a', 'a1'], ['n', 'n1']])
        expect(find(mergedDb, 'a').chats.map((c: any) => c.id)).toEqual(['a2', 'a1'])
        expect(find(mergedDb, 'n')).toEqual(chr('n', { desc: 'new', chats: [{ id: 'n1', message: [] }] }))
    })

    test('a queued chat of a character deactivated elsewhere is reported, not put back', () => {
        const server = { characters: [chr('b')], nodeOnlyArchivedCharacters: [{ chaId: 'a' }] } as any
        const local = { characters: [chr('a', { chats: [{ id: 'a1', message: [] }] }), chr('b')] } as any

        const { mergedDb, skippedArchivedCharIds } = merge(server, local, [['a', 'a1']])
        expect(mergedDb.characters.map((c: any) => c.chaId)).toEqual(['b'])
        expect(skippedArchivedCharIds).toEqual(['a'])
    })

    test('an unloaded local chat is left alone, and a tracked character is still overlaid whole', () => {
        const server = { characters: [chr('a', { desc: 'server', chats: [{ id: 'a1', name: 'renamed', _stub: true }] }), chr('b', { desc: 'server' })] } as any
        const local = { characters: [chr('a', { desc: 'old', chats: [{ id: 'a1', name: 'old', _placeholder: true }] }), chr('b', { desc: 'local', chats: [{ id: 'b1', message: [] }] })] } as any

        const { mergedDb } = merge(server, local, [['a', 'a1'], ['b', 'b1']])
        expect(find(mergedDb, 'a')).toMatchObject({ desc: 'server', chats: [{ id: 'a1', name: 'renamed', _placeholder: true }] })
        expect(find(mergedDb, 'b')).toEqual(chr('b', { desc: 'local', chats: [{ id: 'b1', message: [] }] }))
    })
})

describe('hasAmbiguousCharacterIds', () => {
    test('unique non-empty ids are fine; a missing, empty, or repeated id is ambiguous', () => {
        expect(hasAmbiguousCharacterIds([chr('a'), chr('b')])).toBe(false)
        expect(hasAmbiguousCharacterIds([])).toBe(false)
        expect(hasAmbiguousCharacterIds([chr('a'), { ...chr('x'), chaId: undefined }])).toBe(true)
        expect(hasAmbiguousCharacterIds([chr('a'), chr('')])).toBe(true)
        expect(hasAmbiguousCharacterIds([chr('a'), chr('a')])).toBe(true)
        expect(hasAmbiguousCharacterIds([chr('a'), null])).toBe(true)
    })
})

describe('mergeServerDbWithTrackedLocalChanges — deactivated-character list', () => {
    const stub = (chaId: string) => ({ chaId, name: chaId.toUpperCase(), archivedAt: 1 })

    test('a character deactivated on another device keeps its server record even though this client never saw it', () => {
        const server = { characters: [chr('a')], nodeOnlyArchivedCharacters: [stub('b')] } as any
        const local = { characters: [chr('a'), chr('b', { desc: 'edited here' })], nodeOnlyArchivedCharacters: [] } as any
        const { mergedDb, skippedArchivedCharIds } = mergeServerDbWithTrackedLocalChanges(server, local, toSave({ character: ['b'] }) as any, clone, passChats)
        expect(mergedDb.characters.map((c: any) => c.chaId)).toEqual(['a'])
        expect(mergedDb.nodeOnlyArchivedCharacters).toEqual([stub('b')])
        expect(skippedArchivedCharIds).toEqual(['b'])
    })

    test('a deactivation in flight on this client is kept: stub added, the server\'s active copy removed', () => {
        const server = { characters: [chr('a'), chr('x')], nodeOnlyArchivedCharacters: [] } as any
        const local = { characters: [chr('a')], nodeOnlyArchivedCharacters: [stub('x')] } as any
        const { mergedDb, skippedArchivedCharIds } = mergeServerDbWithTrackedLocalChanges(server, local, toSave() as any, clone, passChats)
        expect(mergedDb.characters.map((c: any) => c.chaId)).toEqual(['a'])
        expect(mergedDb.nodeOnlyArchivedCharacters).toEqual([stub('x')])
        expect(skippedArchivedCharIds).toEqual([])
    })

    test('an activation in flight on this client wins when this client last saw the character deactivated', () => {
        const server = { characters: [chr('a')], nodeOnlyArchivedCharacters: [stub('y')] } as any
        const local = { characters: [chr('a'), chr('y', { desc: 'chatting after activation' })], nodeOnlyArchivedCharacters: [] } as any
        const { mergedDb, skippedArchivedCharIds } = mergeServerDbWithTrackedLocalChanges(server, local, toSave() as any, clone, passChats, new Set(['y']))
        expect(mergedDb.characters.map((c: any) => [c.chaId, c.desc])).toEqual([['a', undefined], ['y', 'chatting after activation']])
        expect(mergedDb.nodeOnlyArchivedCharacters).toEqual([])
        expect(skippedArchivedCharIds).toEqual([])
    })

    test('the same shape without a baseline record is the deactivated-elsewhere case', () => {
        const server = { characters: [chr('a')], nodeOnlyArchivedCharacters: [stub('y')] } as any
        const local = { characters: [chr('a'), chr('y')], nodeOnlyArchivedCharacters: [] } as any
        const { mergedDb, skippedArchivedCharIds } = mergeServerDbWithTrackedLocalChanges(server, local, toSave({ character: ['y'] }) as any, clone, passChats, new Set())
        expect(mergedDb.characters.map((c: any) => c.chaId)).toEqual(['a'])
        expect(mergedDb.nodeOnlyArchivedCharacters).toEqual([stub('y')])
        expect(skippedArchivedCharIds).toEqual(['y'])
    })

    test('a stale local stub does not undo an activation made on another device', () => {
        const server = { characters: [chr('a'), chr('x', { desc: 'activated and edited elsewhere' })], nodeOnlyArchivedCharacters: [] } as any
        const local = { characters: [chr('a')], nodeOnlyArchivedCharacters: [stub('x')] } as any
        const { mergedDb, skippedArchivedCharIds } = mergeServerDbWithTrackedLocalChanges(server, local, toSave() as any, clone, passChats, new Set(['x']))
        expect(mergedDb.characters.map((c: any) => [c.chaId, c.desc])).toEqual([['a', undefined], ['x', 'activated and edited elsewhere']])
        expect(mergedDb.nodeOnlyArchivedCharacters).toEqual([])
        expect(skippedArchivedCharIds).toEqual([])
    })

    test('a character deleted elsewhere while this client still holds its stub is not resurrected', () => {
        const server = { characters: [chr('a')], nodeOnlyArchivedCharacters: [] } as any
        const local = { characters: [chr('a')], nodeOnlyArchivedCharacters: [stub('x')] } as any
        const { mergedDb } = mergeServerDbWithTrackedLocalChanges(server, local, toSave() as any, clone, passChats, new Set(['x']))
        expect(mergedDb.characters.map((c: any) => c.chaId)).toEqual(['a'])
        expect(mergedDb.nodeOnlyArchivedCharacters).toEqual([])
    })

    test('the local list never overwrites the server list wholesale', () => {
        const server = { characters: [], nodeOnlyArchivedCharacters: [stub('p'), stub('q')] } as any
        const local = { characters: [], nodeOnlyArchivedCharacters: [stub('p')] } as any
        const { mergedDb } = mergeServerDbWithTrackedLocalChanges(server, local, toSave() as any, clone, passChats)
        expect(mergedDb.nodeOnlyArchivedCharacters.map((s: any) => s.chaId)).toEqual(['p', 'q'])
        expect(server.nodeOnlyArchivedCharacters).toHaveLength(2)
    })

    test('toSave.plugins overlays localDb.plugins only when true', () => {
        const server = { characters: [], plugins: [{ name: 'server-plugin' }] } as any
        const local = { characters: [], plugins: [{ name: 'local-plugin' }] } as any

        const saved = mergeServerDbWithTrackedLocalChanges(server, local, { ...toSave(), plugins: true } as any, clone, passChats)
        expect(saved.mergedDb.plugins).toEqual([{ name: 'local-plugin' }])

        const kept = mergeServerDbWithTrackedLocalChanges(server, local, { ...toSave(), plugins: false } as any, clone, passChats)
        expect(kept.mergedDb.plugins).toEqual([{ name: 'server-plugin' }])
    })
})

describe('mergeServerDbWithTrackedLocalChanges — baseline 3-way collections, chat ordering & remote archive skip (#phase10)', () => {
    const basePreset1 = { id: 'p1', name: 'P1', mainPrompt: 'base' }
    const basePreset2 = { id: 'p2', name: 'P2', mainPrompt: 'p2' }
    const mod1 = { id: 'm1', name: 'M1', lorebook: [] }
    const plug1 = { name: 'pl1', script: 'v1' }

    test('merges presets, modules, and plugins by identity preserving server additions and remapping botPresetsId', () => {
        const baseline = {
            botPresets: [basePreset1, basePreset2],
            botPresetsId: 1,
            modules: [mod1],
            plugins: [plug1],
            characters: [],
        } as any
        const server = {
            botPresets: [{ id: 'p0', name: 'P0' }, basePreset1, basePreset2, { id: 'p3', name: 'P3' }],
            botPresetsId: 2,
            modules: [mod1, { id: 'm2', name: 'M2' }],
            plugins: [plug1, { name: 'pl2', script: 's2' }],
            characters: [],
        } as any
        const local = {
            botPresets: [{ ...basePreset1, mainPrompt: 'edited-p1' }, basePreset2],
            botPresetsId: 0,
            modules: [{ ...mod1, name: 'M1-edited' }],
            plugins: [{ ...plug1, script: 'local-v1' }],
            characters: [],
        } as any

        const { mergedDb } = mergeServerDbWithTrackedLocalChanges(
            server, local, toSave({ botPreset: true, modules: true, plugins: true }) as any,
            clone, passChats, new Set(), baseline, (v) => v, [], true,
        )
        expect(mergedDb.botPresets.map((p: any) => p.id)).toEqual(['p0', 'p1', 'p2', 'p3'])
        expect(mergedDb.botPresets[1].mainPrompt).toBe('edited-p1')
        expect(mergedDb.botPresetsId).toBe(1) // followed p1 by identity despite server prepend p0
        expect(mergedDb.modules.map((m: any) => [m.id, m.name])).toEqual([['m1', 'M1-edited'], ['m2', 'M2']])
        expect((mergedDb as any).plugins.map((p: any) => [p.name, p.script])).toEqual([['pl1', 'local-v1'], ['pl2', 's2']])
    })

    test('preserves prepended new chat at index 0, local drag reorder, server additions, and selected chat id', () => {
        const baseline = {
            characters: [chr('a', { chats: [{ id: 'old1', name: 'O1', _stub: true }, { id: 'old2', name: 'O2', _stub: true }], chatPage: 0 })],
        } as any
        const server = {
            characters: [chr('a', { chats: [{ id: 'old1', name: 'O1', _stub: true }, { id: 'old2', name: 'O2', _stub: true }, { id: 'sNew', name: 'SN', _stub: true }], chatPage: 0 })],
        } as any
        // Case A: prepend new chat + select it (chatPage = 0), with new in pendingChats too
        const localPrepend = {
            characters: [chr('a', { chats: [{ id: 'new', name: 'New', message: [] }, { id: 'old1', name: 'O1', message: [] }, { id: 'old2', name: 'O2', message: [] }], chatPage: 0 })],
        } as any
        const prepended = mergeServerDbWithTrackedLocalChanges(
            server, localPrepend, toSave() as any, clone, passChats, new Set(), baseline, (v) => v, [['a', 'new']], true,
        )
        const aPrep = prepended.mergedDb.characters[0]
        expect(aPrep.chats.map((c: any) => c.id)).toEqual(['new', 'old1', 'old2', 'sNew'])
        expect(aPrep.chatPage).toBe(0)

        // Case B: local drag-reordered [old2, old1] and stayed on old2 (chatPage = 0)
        const localDrag = {
            characters: [chr('a', { chats: [{ id: 'old2', name: 'O2', message: [] }, { id: 'old1', name: 'O1', message: [] }], chatPage: 0 })],
        } as any
        const dragged = mergeServerDbWithTrackedLocalChanges(
            server, localDrag, toSave() as any, clone, passChats, new Set(), baseline, (v) => v, [], true,
        )
        const aDrag = dragged.mergedDb.characters[0]
        expect(aDrag.chats.map((c: any) => c.id)).toEqual(['old2', 'old1', 'sNew'])
        expect(aDrag.chatPage).toBe(0)
    })

    test('reports character-only local edits discarded when character is archived remotely', () => {
        const baseline = { characters: [chr('a', { desc: 'base' }), chr('b', { desc: 'same' })] } as any
        const server = { characters: [], nodeOnlyArchivedCharacters: [{ chaId: 'a' }, { chaId: 'b' }] } as any
        const local = { characters: [chr('a', { desc: 'edited-name' }), chr('b', { desc: 'same' })] } as any

        const { mergedDb, skippedArchivedCharIds } = mergeServerDbWithTrackedLocalChanges(
            server, local, toSave() as any, clone, passChats, new Set(), baseline, (v) => v, [], true,
        )
        expect(mergedDb.characters).toEqual([])
        expect(skippedArchivedCharIds).toEqual(['a'])
    })

    test('mergeCharactersByBaseline preserves independently added server chat and edited body on tracked character (#phase11)', () => {
        const baseline = {
            characters: [chr('a', { chats: [{ id: 'old', name: 'Old', _stub: true }], chatPage: 0 })],
        } as any
        const server = {
            characters: [chr('a', { chats: [{ id: 'old', name: 'Old', _stub: true }, { id: 'remote', name: 'Remote', _stub: true }], chatPage: 0 })],
        } as any
        const local = {
            characters: [chr('a', {
                chats: [
                    { id: 'local', name: 'Local', message: [{ role: 'user', data: 'hi' }] },
                    { id: 'old', name: 'Old', message: [{ role: 'char', data: 'edited-old' }] },
                ],
                chatPage: 0,
            })],
        } as any
        const convert = (chats: any[]) => chats.map((c) => ({ ...c, _stub: undefined, _placeholder: true }))

        const { mergedDb } = mergeServerDbWithTrackedLocalChanges(
            server, local, toSave({ character: ['a'], chat: [['a', 'old']] }) as any,
            clone, convert, new Set(), baseline, (v) => v, [], true,
        )
        const mergedChar = mergedDb.characters[0]
        expect(mergedChar.chats.map((c: any) => c.id)).toEqual(['local', 'old', 'remote'])
        expect(mergedChar.chats[1].message).toEqual([{ role: 'char', data: 'edited-old' }])
        expect(mergedChar.chats[2]).toMatchObject({ id: 'remote', _placeholder: true })
    })

    test('keeps active chat selected when an unselected pending chat is restored before it (#phase11)', () => {
        const server = {
            characters: [chr('a', { chats: [{ id: 'y', name: 'Y', _stub: true }], chatPage: 0 })],
        } as any
        const local = {
            characters: [chr('a', {
                chats: [
                    { id: 'x', name: 'X', message: [{ role: 'user', data: 'pending' }] },
                    { id: 'y', name: 'Y', _placeholder: true },
                ],
                chatPage: 1,
            })],
        } as any
        const convert = (chats: any[]) => chats.map((c) => ({ ...c, _stub: undefined, _placeholder: true }))

        const { mergedDb } = mergeServerDbWithTrackedLocalChanges(
            server, local, toSave() as any, clone, convert, new Set(), null, (v) => v, [['a', 'x']], false,
        )
        expect(mergedDb.characters[0].chats.map((c: any) => c.id)).toEqual(['x', 'y'])
        expect(mergedDb.characters[0].chatPage).toBe(1)
    })

    test('local preset reorder without changing active preset identity preserves remote selection (#phase11)', () => {
        const pA = { id: 'a', name: 'A' }
        const pB = { id: 'b', name: 'B' }
        const pC = { id: 'c', name: 'C' }
        const baseline = { botPresets: [pA, pB, pC], botPresetsId: 0, characters: [] } as any
        const server = { botPresets: [pA, pB, pC], botPresetsId: 2, characters: [] } as any
        const local = { botPresets: [pB, pA, pC], botPresetsId: 1, characters: [] } as any

        const { mergedDb } = mergeServerDbWithTrackedLocalChanges(
            server, local, toSave({ botPreset: true }) as any,
            clone, passChats, new Set(), baseline, (v) => v, [], true,
        )
        expect(mergedDb.botPresets.map((p: any) => p.id)).toEqual(['b', 'a', 'c'])
        expect(mergedDb.botPresetsId).toBe(2)
    })

    test('tracked character and pending chat reverted back to baseline produce no skippedArchivedCharIds (#phase11)', () => {
        const baseChat = { id: 'a1', name: 'A1', message: [{ role: 'user', data: 'same' }] }
        const baseline = { characters: [chr('a', { desc: 'same', chats: [baseChat] })] } as any
        const server = { characters: [], nodeOnlyArchivedCharacters: [{ chaId: 'a' }] } as any
        const local = { characters: [chr('a', { desc: 'same', chats: [{ ...baseChat }] })] } as any

        const { mergedDb, skippedArchivedCharIds } = mergeServerDbWithTrackedLocalChanges(
            server, local, toSave({ character: ['a'], chat: [['a', 'a1']] }) as any,
            clone, passChats, new Set(), baseline, (v) => v, [['a', 'a1']], true,
        )
        expect(mergedDb.characters).toEqual([])
        expect(skippedArchivedCharIds).toEqual([])
    })

    test('pending body overlay preserves concurrently merged chat stub metadata (#phase12)', () => {
        const baseline = {
            characters: [chr('a', { chats: [{ id: 'old', name: 'Old', lastDate: 1, _stub: true }], chatPage: 0 })],
        } as any
        const server = {
            characters: [chr('a', {
                chats: [{ id: 'old', name: 'Remote Renamed', lastDate: 999, folderId: 'f-remote', _stub: true }],
                chatPage: 0,
            })],
        } as any
        const local = {
            characters: [chr('a', {
                chats: [{ id: 'old', name: 'Old', lastDate: 1, message: [{ role: 'char', data: 'edited-local' }] }],
                chatPage: 0,
            })],
        } as any
        const convert = (chats: any[]) => chats.map((c) => ({ ...c, _stub: undefined, _placeholder: true }))

        const { mergedDb } = mergeServerDbWithTrackedLocalChanges(
            server, local, toSave({ character: ['a'], chat: [['a', 'old']] }) as any,
            clone, convert, new Set(), baseline, (v) => v, [['a', 'old']], true,
        )
        const mergedOld = mergedDb.characters[0].chats[0]
        expect(mergedOld.message).toEqual([{ role: 'char', data: 'edited-local' }])
        expect(mergedOld.name).toBe('Remote Renamed')
        expect(mergedOld.folderId).toBe('f-remote')
        expect(mergedOld.lastDate).toBe(999)
    })

    test('baseline-enabled merge preserves pending insertion selection and server switch when local selection unchanged (#phase12)', () => {
        const convert = (chats: any[]) => chats.map((c) => ({ ...c, _stub: undefined, _placeholder: true }))
        // Case A: baseline-enabled pending restoration keeps active y selected when x is restored before it.
        const baselineA = {
            characters: [chr('a', { chats: [{ id: 'x', name: 'X', _stub: true }, { id: 'y', name: 'Y', _stub: true }], chatPage: 1 })],
        } as any
        const serverA = {
            characters: [chr('a', { chats: [{ id: 'y', name: 'Y', _stub: true }], chatPage: 0 })],
        } as any
        const localA = {
            characters: [chr('a', {
                chats: [
                    { id: 'x', name: 'X', message: [{ role: 'user', data: 'pending-x' }] },
                    { id: 'y', name: 'Y', _placeholder: true },
                ],
                chatPage: 1,
            })],
        } as any
        const mergedA = mergeServerDbWithTrackedLocalChanges(
            serverA, localA, toSave() as any, clone, convert, new Set(), baselineA, (v) => v, [['a', 'x']], true,
        ).mergedDb.characters[0]
        expect(mergedA.chats.map((c: any) => c.id)).toEqual(['x', 'y'])
        expect(mergedA.chatPage).toBe(1)

        // Case B: local stayed on baseline selection x while server switched to y -> y wins.
        const baselineB = {
            characters: [chr('a', { chats: [{ id: 'x', name: 'X', _stub: true }, { id: 'y', name: 'Y', _stub: true }], chatPage: 0 })],
        } as any
        const serverB = {
            characters: [chr('a', { chats: [{ id: 'x', name: 'X', _stub: true }, { id: 'y', name: 'Y', _stub: true }], chatPage: 1 })],
        } as any
        const localB = {
            characters: [chr('a', {
                chats: [{ id: 'x', name: 'X', _placeholder: true }, { id: 'y', name: 'Y', _placeholder: true }],
                chatPage: 0,
            })],
        } as any
        const mergedB = mergeServerDbWithTrackedLocalChanges(
            serverB, localB, toSave() as any, clone, convert, new Set(), baselineB, (v) => v, [], true,
        ).mergedDb.characters[0]
        expect(mergedB.chatPage).toBe(1)
    })

    test('hydrated reverted chat with stub baseline and synced digest emits no archive warning (#phase12)', () => {
        const hydratedBody = { id: 'a1', name: 'A1', lastDate: 10, message: [{ role: 'user', data: 'hydrated' }] }
        const baseline = { characters: [chr('a', { desc: 'same', chats: [{ id: 'a1', name: 'A1', lastDate: 10, _stub: true }] })] } as any
        const server = { characters: [], nodeOnlyArchivedCharacters: [{ chaId: 'a' }] } as any
        const digests = new Map([['a\0a1', computeClientChatBodyDigest(hydratedBody)]])

        const cleanLocal = { characters: [chr('a', { desc: 'same', chats: [clone(hydratedBody)] })] } as any
        const cleanRes = mergeServerDbWithTrackedLocalChanges(
            server, cleanLocal, toSave({ character: ['a'], chat: [['a', 'a1']] }) as any,
            clone, passChats, new Set(), baseline, (v) => v, [['a', 'a1']], true, false, digests,
        )
        expect(cleanRes.skippedArchivedCharIds).toEqual([])

        const dirtyLocal = {
            characters: [chr('a', {
                desc: 'same',
                chats: [{ ...clone(hydratedBody), message: [{ role: 'user', data: 'modified' }] }],
            })],
        } as any
        const dirtyRes = mergeServerDbWithTrackedLocalChanges(
            server, dirtyLocal, toSave({ character: ['a'], chat: [['a', 'a1']] }) as any,
            clone, passChats, new Set(), baseline, (v) => v, [['a', 'a1']], true, false, digests,
        )
        expect(dirtyRes.skippedArchivedCharIds).toEqual(['a'])
    })
})
