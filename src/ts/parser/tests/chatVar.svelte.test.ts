import fc from 'fast-check'
import { writable } from 'svelte/store'
import { beforeEach, expect, test, vi } from 'vitest'
import { DBState } from '../../stores.svelte'
import { getActiveParserContext, getChatVar, getChatVarOf, getGlobalChatVar, runWithParserContext, setChatVar, setChatVarOf } from '../chatVar.svelte'
import { resetChatVariables } from './cbs/lib'

//#region module mocks

vi.mock(
  import('../../storage/database.svelte'),
  () =>
    ({
      appVer: '1234.5.67',
      getCurrentCharacter: () => ({}),
      getCurrentChat: () => ({}),
      getDatabase: () => ({}),
    } as typeof import('../../storage/database.svelte'))
)

vi.mock(import('../../globalApi.svelte'), () => ({
  aiWatermarkingLawApplies: () => false,
  getFileSrc: () => Promise.resolve(''),
}))

vi.mock(import('../../stores.svelte'), () => {
  return {
    DBState: {
      db: {
        characters: [
          {
            chatPage: 0,
            chats: [
              {
                scriptstate: {},
              },
            ],
            defaultVariables: '',
          },
        ],
        globalChatVariables: {},
        templateDefaultVariables: '',
      },
    },
    selIdState: {
      selId: 0,
    },
    selectedCharID: writable(0),
  } as typeof import('../../stores.svelte')
})

//#endregion

const anyValidDefaultVarKey = fc.string({ minLength: 1, unit: 'grapheme' }).filter((s) => !/[=\n]/.test(s))
const anyValidDefaultVarValue = fc
  .anything()
  .map(JSON.stringify)
  .filter((s) => s !== undefined && !/[=\n]/.test(s))

beforeEach(() => {
  vi.resetAllMocks()
  resetChatVariables()
})

test('can get a character default variable', () => {
  fc.assert(
    fc.property(anyValidDefaultVarKey, anyValidDefaultVarValue, (key, value) => {
      DBState.db.characters[0].defaultVariables = `${key}=${value}`
      expect(getChatVar(key)).toBe(value)
    })
  )
})

test('can get a template default variable', () => {
  fc.assert(
    fc.property(anyValidDefaultVarKey, anyValidDefaultVarValue, (key, value) => {
      DBState.db.templateDefaultVariables = `${key}=${value}`
      expect(getChatVar(key)).toBe(value)
    })
  )
})

test('can set and get a chat variable', () => {
  fc.assert(
    fc.property(
      fc.string({ unit: 'grapheme' }),
      fc
        .anything()
        .filter((v) => v !== undefined)
        .map(JSON.stringify),
      (key, value) => {
        setChatVar(key, value)
        expect(getChatVar(key)).toBe(value)
      }
    )
  )
})

test('can set a chat variable over its default value', () => {
  DBState.db.characters[0].defaultVariables = 'char=default'
  DBState.db.templateDefaultVariables = 'template=default'

  setChatVar('char', 'overridden')
  setChatVar('template', 'overridden')

  expect(getChatVar('char')).toBe('overridden')
  expect(getChatVar('template')).toBe('overridden')
})

test('can set and get a variable of a chat that is not open', () => {
  DBState.db.characters[0].defaultVariables = 'shared=open default'
  DBState.db.templateDefaultVariables = 'template=default'
  const other = { scriptstate: {} } as never

  expect(setChatVarOf(other, 'picked', 'A')).toBe(true)
  expect(setChatVarOf(other, 'picked', 'A')).toBe(false)

  expect(getChatVarOf(other, 'picked')).toBe('A')
  expect(getChatVar('picked')).toBe('null')
  expect(getChatVarOf(other, 'shared', 'shared=other default')).toBe('other default')
  expect(getChatVarOf(other, 'template')).toBe('default')
})

test('can get a global chat variable', () => {
  fc.assert(
    fc.property(
      fc.string({ unit: 'grapheme' }),
      fc
        .anything()
        .filter((v) => v !== undefined)
        .map(JSON.stringify),
      (key, value) => {
        DBState.db.globalChatVariables[`toggle_${key}`] = value

        expect(getGlobalChatVar(`toggle_${key}`)).toBe(value)
      }
    )
  )
})

test('returns "null" for undefined variables', () => {
  fc.assert(
    fc.property(fc.string({ unit: 'grapheme' }), (key) => {
      expect(getChatVar(key)).toBe('null')
      expect(getGlobalChatVar(`toggle_${key}`)).toBe('null')
    })
  )
})

test('nested parsing inherits omitted fields and restores the outer room after an inner exception', () => {
  const a = { chat: { scriptstate: { $score: 'a' } } as never, toggleSnapshot: { toggle_mode: 'A' }, triggerId: 'trigger-a' }
  const b = { chat: { scriptstate: { $score: 'b' } } as never, toggleSnapshot: { toggle_mode: 'B' }, triggerId: 'trigger-b' }
  const read = () => [getChatVar('score'), getGlobalChatVar('toggle_mode'), getActiveParserContext()?.triggerId]
  runWithParserContext(a, () => {
    expect(runWithParserContext({}, read)).toEqual(['a', 'A', 'trigger-a'])
    expect(() => runWithParserContext(b, () => {
      expect(read()).toEqual(['b', 'B', 'trigger-b'])
      throw Error('inner parse')
    })).toThrow('inner parse')
    expect(read()).toEqual(['a', 'A', 'trigger-a'])
  })
  expect(getActiveParserContext()).toBeNull()
})

test('separate asynchronous continuations reenter their captured contexts only during each parse', async () => {
  const owners = ['a', 'b'].map(id => ({ chat: { scriptstate: { $score: id } } as never, triggerId: id }))
  const results = await Promise.all(owners.map(async ctx => {
    await Promise.resolve()
    expect(getActiveParserContext()).toBeNull()
    return runWithParserContext(ctx, () => [getChatVar('score'), getActiveParserContext()?.triggerId])
  }))
  expect(results).toEqual([['a', 'a'], ['b', 'b']])
  expect(getActiveParserContext()).toBeNull()
})

test('rejects a Promise-returning context callback and unwinds the active room', () => {
  // @ts-expect-error Parser context is scoped to a synchronous call.
  expect(() => runWithParserContext({}, async () => 1)).toThrow('Parser contexts must be synchronous')
  expect(getActiveParserContext()).toBeNull()
})
