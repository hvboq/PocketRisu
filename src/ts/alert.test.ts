import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { get, writable } from 'svelte/store'

vi.mock('./stores.svelte', () => ({
    alertStore: writable({ type: 'none', msg: '' }),
    togglePresetsOpenStore: writable(false),
}))
vi.mock('./storage/database.svelte', () => ({ getDatabase: () => ({}), nodeOnlyVer: 'test' }))
vi.mock('../lang', () => ({ language: {} }))
vi.mock('./log', () => ({ addLog: () => {} }))
vi.mock('./log-capture', () => ({ nativeConsoleError: () => {} }))
vi.mock('svelte-sonner', () => ({ toast: Object.assign(() => {}, { error: () => {}, success: () => {}, info: () => {}, warning: () => {} }) }))

const { alertConfirm, alertModuleSelect, waitAlert } = await import('./alert')
const { alertStore } = await import('./stores.svelte')

beforeEach(() => {
    vi.useFakeTimers()
    alertStore.set({ type: 'none', msg: '' })
})

afterEach(() => {
    vi.useRealTimers()
})

describe('waitAlert / alertConfirm', () => {
    test('waitAlert resolves immediately when alertStore is already none', async () => {
        await expect(waitAlert()).resolves.toBeUndefined()
        expect(vi.getTimerCount()).toBe(0)
    })

    test('waitAlert resolves without timer polling when alertStore returns to none', async () => {
        alertStore.set({ type: 'ask', msg: 'Confirm?' })
        let resolved = false
        const pending = waitAlert().then(() => {
            resolved = true
        })

        expect(vi.getTimerCount()).toBe(0)
        await Promise.resolve()
        expect(resolved).toBe(false)

        alertStore.set({ type: 'none', msg: '' })
        await pending
        expect(resolved).toBe(true)
        expect(vi.getTimerCount()).toBe(0)
    })

    test('alertConfirm resolves true on yes and false on no without timers', async () => {
        const yesPending = alertConfirm('Proceed?')
        expect(get(alertStore)).toEqual({ type: 'ask', msg: 'Proceed?' })
        alertStore.set({ type: 'none', msg: 'yes' })
        await expect(yesPending).resolves.toBe(true)

        const noPending = alertConfirm('Proceed again?')
        expect(get(alertStore)).toEqual({ type: 'ask', msg: 'Proceed again?' })
        alertStore.set({ type: 'none', msg: 'no' })
        await expect(noPending).resolves.toBe(false)
        expect(vi.getTimerCount()).toBe(0)
    })

    test('alertModuleSelect resolves via store subscription without timers', async () => {
        const pending = alertModuleSelect()
        expect(get(alertStore)).toEqual({ type: 'selectModule', msg: '' })
        alertStore.set({ type: 'none', msg: 'mod-1' })
        await expect(pending).resolves.toBe('mod-1')
        expect(vi.getTimerCount()).toBe(0)
    })
})
