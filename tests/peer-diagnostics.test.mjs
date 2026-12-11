import assert from "node:assert/strict";
import test from "node:test";
import { setImmediate as flush } from "node:timers/promises";

function setupPage() {
  const element = () => ({ children: [], dataset: {}, classList: { toggle() {} },
    append(el) { this.children.push(el); }, setAttribute() {}, addEventListener() {}, remove() {},
    replaceChildren() {}, reset() {}, add() {},
  });
  const elements = new Map();
  const $ = id => { if (!elements.has(id)) elements.set(id, element()); return elements.get(id); };
  globalThis.document = { getElementById: $, createElement: element };
  globalThis.HTMLMediaElement = globalThis.Option = class {};
  globalThis.location = new URL("http://localhost/");
  return $;
}

test("capacity counts sessions and reuses a departed peer's slot", async t => {
  const $ = setupPage();
  const { startCall } = await import("../web/peer.js");
  const lifetime = new AbortController(); t.after(() => lifetime.abort());
  const receive = startCall({ async send() {}, async announce() {} }, lifetime.signal, "Me", () => {}, 16);
  const count = $("participant-count");
  assert.equal(count.textContent, "1/16");
  const peer = i => ({ session: String(i), name: `Peer ${i}` });
  for (let i = 1; i <= 16; i++) receive(peer(i), { Presence: { dial: false } });
  await flush();
  assert.equal($("peers").children.length, 16); // self and 15 remotes, not the 17th session
  assert.equal(count.textContent, "16/16");
  receive(peer(1), "Left");
  assert.equal(count.textContent, "15/16");
  receive(peer(16), { Presence: { dial: false } });
  assert.equal(count.textContent, "16/16");
  lifetime.abort();
  assert.equal(count.textContent, "");
});
