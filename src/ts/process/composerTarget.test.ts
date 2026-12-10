import { describe, expect, it, vi } from 'vitest'

const mocks = vi.hoisted(() => ({
    db: { characters: [] as any[] },
    fetchChat: vi.fn(),
}))
vi.mock('../stores.svelte', () => ({ DBState: { get db() { return mocks.db } } }))
vi.mock('../globalApi.svelte', () => ({ forageStorage: { realStorage: null } }))
vi.mock('../storage/database.svelte', () => ({ isChatStub: () => false }))
vi.mock('../storage/chatDeltaSync', () => ({
    createChatDeltaSync: () => ({ fetchChat: mocks.fetchChat }),
    indexedDbChatCopies: {},
}))

const { prepareComposerTarget } = await import('./composerTarget')

describe('composer target', () => {
    it('assigns a stable ID to a legacy chat before the selected page changes', async () => {
        const first: any = { message: [] }
        const second: any = { id: 'second', message: [] }
        const char: any = { chaId: 'alice', chatPage: 0, chats: [first, second] }
        mocks.db.characters = [char]
        const preparing = prepareComposerTarget(char)
        char.chatPage = 1
        const result = await preparing
        expect(first.id).toBeTruthy()
        expect(result?.target).toEqual({ chaId: 'alice', chatId: first.id })
        expect(result?.chat).toBe(first)
    })

    it('keeps the original placeholder target after selection changes during hydration', async () => {
        let finish!: (chat: any) => void
        mocks.fetchChat.mockReturnValueOnce(new Promise((resolve) => { finish = resolve }))
        const first: any = { id: 'first', _placeholder: true, message: [] }
        const second: any = { id: 'second', message: [] }
        const char: any = { chaId: 'alice', chatPage: 0, chats: [first, second] }
        const other: any = { chaId: 'bob', chatPage: 0, chats: [{ id: 'bob-chat', message: [] }] }
        mocks.db.characters = [char, other]
        const preparing = prepareComposerTarget(char)
        char.chatPage = 1
        mocks.db.characters = [other, char]
        const hydrated = { id: 'first', message: [{ role: 'user', data: 'synthetic' }] }
        finish(hydrated)
        const result = await preparing
        expect(mocks.fetchChat).toHaveBeenCalledWith('alice', 0, 'first')
        expect(result?.target).toEqual({ chaId: 'alice', chatId: 'first' })
        expect(result?.chat).toBe(hydrated)
    })

    it('does not invent an ID for an unidentifiable placeholder', async () => {
        const chat: any = { _placeholder: true, message: [] }
        const char: any = { chaId: 'alice', chatPage: 0, chats: [chat] }
        mocks.db.characters = [char]
        expect(await prepareComposerTarget(char)).toBeNull()
        expect(chat.id).toBeUndefined()
    })
})
