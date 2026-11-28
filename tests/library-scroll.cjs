const fs = require('node:fs');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const source = fs.readFileSync(require('node:path').join(__dirname, '../app.js'), 'utf8');
const nodes = new Map();
const $ = id => { if (!nodes.has(id)) nodes.set(id, { removeAttribute() {}, focus() {} }); return nodes.get(id); };
const window = { scrollY: 1800, scrollTo({top}) { this.scrollY = top; } };
const context = vm.createContext({ $, window, current: undefined, libraryScroll: 0,
  playbackVersion: 0, nativeFrameTimer: undefined, clearTimeout() {},
  video: { pause() {}, removeAttribute() {}, load() {} }, playbackStatus() {},
  size() { return ''; }, path() { return ''; }, setPlaybackReady() {}, preparePlayback() {},
});
vm.runInContext(source.slice(source.indexOf('function openFile('), source.indexOf('function switchTab(')), context);
context.openFile({name: 'clip.mp4'});
assert.equal(window.scrollY, 0);
window.scrollY = 120;
context.goBack();
assert.equal(window.scrollY, 1800);
// A repeated back call must not move a library the user has since scrolled.
window.scrollY = 2200;
context.goBack();
assert.equal(window.scrollY, 2200);
context.openFile({name: 'screenshot.png'});
context.goBack();
assert.equal(window.scrollY, 2200);
console.log('Library scroll regression checks passed.');
