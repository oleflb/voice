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

test("a delayed stats read cannot revive a failed path", async t => {
  const $ = setupPage();
  const result = Promise.withResolvers();
  let pc;
  globalThis.RTCPeerConnection = class {
    iceConnectionState = "checking";
    constructor() { pc = this; }
    async getStats() { return result.promise; }
    addTransceiver() { return { sender: { replaceTrack() {} } }; }
    createDataChannel() { return { label: "voice" }; }
    createOffer() { return { type: "offer" }; }
    setLocalDescription(sdp) { this.localDescription = sdp; }
    close() {}
  };
  const { startCall, selectedPath } = await import("../web/peer.js");
  const stats = new Map(Object.entries({
    transport: { type: "transport", selectedCandidatePairId: "selected" },
    other: { type: "candidate-pair", state: "succeeded", currentRoundTripTime: 2 },
    selected: { type: "candidate-pair", localCandidateId: "local", remoteCandidateId: "remote", currentRoundTripTime: .027 },
    local: { candidateType: "host", protocol: "udp", address: "::1", port: 4321 },
    remote: { candidateType: "srflx" },
  }));
  assert.match(selectedPath(stats), /Direct UDP host \[::1\]:4321 → srflx \(address hidden\) · RTT 27 ms/);
  assert.match(selectedPath(new Map([...stats, ["remote", { candidateType: "relay" }]])), /^Relayed UDP/);
  assert.equal(selectedPath(new Map([["other", stats.get("other")]])), "none reported");
  const lifetime = new AbortController(); t.after(() => lifetime.abort());
  const receive = startCall({ async send() {}, async announce() {} }, lifetime.signal, "Me", () => {}, 16);
  receive({ session: "1", name: "Peer" }, { Presence: { dial: true } });
  await flush();
  const row = $("peers").children[1];
  const tip = row.children.find(el => el.className === "peer-details");
  row.onpointerenter();
  assert.match(tip.textContent, /waiting for answer/);
  pc.iceConnectionState = "failed";
  pc.oniceconnectionstatechange();
  result.resolve(stats);
  await flush();
  assert.match(tip.textContent, /Last failure: .*ICE: failed/);
  assert.doesNotMatch(tip.textContent, /4321/);
});
