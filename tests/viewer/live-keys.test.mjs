import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const src = readFileSync(new URL('../../crates/ictl-viewer/web/js/screen.js', import.meta.url), 'utf8');
const part = src.slice(src.indexOf('const KEY_USAGE'), src.indexOf('const K = { q'));
const load = platform => new Function('navigator', `const globalThis = { navigator }; ${part}; return keyChord;`)({ platform });
const ev = (code, key, on = {}, locks = []) => ({ code, key, ctrlKey: false, shiftKey: false, altKey: false, metaKey: false,
  getModifierState: n => locks.includes(n), ...on });
const pc = load('Win32'), mac = load('MacIntel');

test('keys go by their physical place, dead keys included', () => {
  assert.deepEqual(pc(ev('KeyA', 'a')), { key: 0x04, modifiers: [] });
  assert.deepEqual(pc(ev('KeyZ', 'Z', { shiftKey: true })), { key: 0x1D, modifiers: [0xE1] });
  assert.deepEqual(pc(ev('Semicolon', 'ñ')), { key: 0x33, modifiers: [] });
  assert.deepEqual(pc(ev('Quote', 'Dead')), { key: 0x34, modifiers: [] });
  assert.deepEqual(pc(ev('Digit1', '1')).key, 0x1E);
  assert.deepEqual(pc(ev('Digit0', '0')).key, 0x27);
  assert.deepEqual(pc(ev('Numpad0', '0')).key, 0x62);
  assert.deepEqual(pc(ev('Numpad4', 'ArrowLeft')).key, 0x50);
  assert.equal(pc(ev('F5', 'F5')), null);
  assert.equal(pc(ev('ShiftLeft', 'Shift', { shiftKey: true })), null);
});
test('AltGr is Option alone, Ctrl is Command off a Mac', () => {
  assert.deepEqual(pc(ev('Digit2', '@', { ctrlKey: true, altKey: true }, ['AltGraph'])), { key: 0x1F, modifiers: [0xE6] });
  assert.deepEqual(pc(ev('KeyC', 'c', { ctrlKey: true })), { key: 0x06, modifiers: [0xE3] });
  assert.deepEqual(mac(ev('KeyC', 'c', { metaKey: true })), { key: 0x06, modifiers: [0xE3] });
  assert.deepEqual(mac(ev('KeyC', 'c', { ctrlKey: true })), { key: 0x06, modifiers: [0xE0] });
});
test('Caps Lock shifts letters only', () => {
  assert.deepEqual(pc(ev('KeyA', 'A', {}, ['CapsLock'])).modifiers, [0xE1]);
  assert.deepEqual(pc(ev('KeyA', 'a', { shiftKey: true }, ['CapsLock'])).modifiers, []);
  assert.deepEqual(pc(ev('Digit1', '1', {}, ['CapsLock'])).modifiers, []);
});
test('the ISO keys left of 1 and of Z are swapped for the device, not the US grave key', () => {
  assert.equal(pc(ev('Backquote', '\u00ba')).key, 0x64);
  assert.equal(pc(ev('IntlBackslash', '<')).key, 0x35);
  assert.equal(pc(ev('Backquote', '`')).key, 0x35);
});
