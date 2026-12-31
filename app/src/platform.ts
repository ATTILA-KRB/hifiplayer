// Wording and keys that differ between Windows and the Mac.

import type { Backend } from './api'

export const isMac = typeof navigator !== 'undefined' && /Mac/.test(navigator.userAgent)

/** "this PC" / "this Mac" */
export const COMPUTER = isMac ? 'Mac' : 'PC'
export const DEFAULT_DEVICE = isMac ? 'Mac default' : 'Windows default'

/** Outputs this system offers, the usual one first. */
export const BACKENDS: Backend[] = isMac ? ['coreaudio'] : ['wasapi', 'asio']

const NAMES: Record<Backend, [short: string, long: string]> = {
  wasapi: ['WASAPI', 'WASAPI Exclusive'],
  asio: ['ASIO', 'ASIO'],
  coreaudio: ['CoreAudio', 'CoreAudio Exclusive'],
}
export const backendName = (b: Backend) => NAMES[b][0]
export const backendTitle = (b?: Backend) => NAMES[b ?? BACKENDS[0]][1]

/** The main shortcut key: Cmd on a Mac, Ctrl elsewhere. */
export const modKey = (e: KeyboardEvent) => (isMac ? e.metaKey : e.ctrlKey)
export const MOD = isMac ? '⌘' : 'Ctrl'
export const ALT = isMac ? '⌥' : 'Alt'
export const GLOBAL_MODS = isMac ? '⌃ + ⌥ + ⌘' : 'Ctrl + Alt'
