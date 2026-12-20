// A WebRTC peer in headless Chromium for crates/signal-fish-webrtc's browser
// interop tests (tests/browser_interop.rs).
//
// The page holds one RTCPeerConnection with the Signal Fish channel layout:
// "reliable" (ordered) and "unreliable" (unordered, maxRetransmits 0). It
// echoes every message on the channel it arrived on. The test talks to it
// through JSON lines: commands on stdin, events on stdout.
//
// Commands: {"op":"start","initiate":bool}
//           {"op":"signal","kind":"Offer"|"Answer"|"IceCandidate","value":string}
//           {"op":"close","label":string}  {"op":"open","label":string}
//           {"op":"reopen","label":string} (close, then open at once)
//           {"op":"end"}  {"op":"quit"}
// Events:   {"ev":"ready"}  {"ev":"signal","kind":string,"value":string}
//           {"ev":"open","label","ordered","maxRetransmits","maxPacketLifeTime"}
//           {"ev":"closed","label"}  {"ev":"message","label","data":[bytes]}
//           {"ev":"state","state"}  {"ev":"error","message"}  {"ev":"log","text"}
//
// Signals use the Signal Fish convention: SDP text for Offer and Answer, and
// the JSON of RTCIceCandidateInit for IceCandidate. Remote candidates that
// arrive before the remote description wait for it, as in a browser client.
import { createInterface } from "node:readline";
import { chromium } from "playwright";

const emit = (message) => {
  process.stdout.write(`${JSON.stringify(message)}\n`);
};

function installPeer() {
  const emit = (message) => window.signalFishEmit(message);
  const modes = {
    reliable: { ordered: true },
    unreliable: { ordered: false, maxRetransmits: 0 },
  };
  const channels = new Map();
  const heldCandidates = [];
  let connection = null;

  const signal = (kind, value) => emit({ ev: "signal", kind, value });

  const wire = (channel) => {
    channel.binaryType = "arraybuffer";
    channels.set(channel.label, channel);
    channel.onopen = () =>
      emit({
        ev: "open",
        label: channel.label,
        ordered: channel.ordered,
        maxRetransmits: channel.maxRetransmits,
        maxPacketLifeTime: channel.maxPacketLifeTime,
      });
    channel.onclose = () => {
      if (channels.get(channel.label) === channel) {
        channels.delete(channel.label);
      }
      emit({ ev: "closed", label: channel.label });
    };
    channel.onmessage = (event) => {
      const bytes = new Uint8Array(event.data);
      emit({ ev: "message", label: channel.label, data: Array.from(bytes) });
      if (channel.readyState === "open") {
        channel.send(bytes);
      }
    };
  };

  const open = (label) => wire(connection.createDataChannel(label, modes[label]));

  const applyHeldCandidates = async () => {
    while (heldCandidates.length > 0) {
      await connection.addIceCandidate(heldCandidates.shift());
    }
  };

  window.signalFishHandle = async (command) => {
    switch (command.op) {
      case "start":
        connection = new RTCPeerConnection();
        connection.onicecandidate = (event) => {
          if (event.candidate) {
            signal("IceCandidate", JSON.stringify(event.candidate.toJSON()));
          }
        };
        connection.ondatachannel = (event) => wire(event.channel);
        connection.onconnectionstatechange = () =>
          emit({ ev: "state", state: connection.connectionState });
        if (command.initiate) {
          open("reliable");
          open("unreliable");
          await connection.setLocalDescription(await connection.createOffer());
          signal("Offer", connection.localDescription.sdp);
        }
        return;
      case "signal":
        if (command.kind === "Offer") {
          await connection.setRemoteDescription({ type: "offer", sdp: command.value });
          await applyHeldCandidates();
          await connection.setLocalDescription(await connection.createAnswer());
          signal("Answer", connection.localDescription.sdp);
        } else if (command.kind === "Answer") {
          await connection.setRemoteDescription({ type: "answer", sdp: command.value });
          await applyHeldCandidates();
        } else if (command.kind === "IceCandidate") {
          const candidate = JSON.parse(command.value);
          if (connection.remoteDescription) {
            await connection.addIceCandidate(candidate);
          } else {
            heldCandidates.push(candidate);
          }
        }
        return;
      case "close":
        channels.get(command.label)?.close();
        return;
      case "open":
        open(command.label);
        return;
      case "reopen":
        channels.get(command.label)?.close();
        open(command.label);
        return;
      case "end":
        connection.close();
        return;
      default:
        throw new Error(`unknown command ${command.op}`);
    }
  };
}

const browser = await chromium.launch({ args: ["--disable-gpu"] });
try {
  const page = await browser.newPage();
  page.on("console", (message) => emit({ ev: "log", text: message.text() }));
  page.on("pageerror", (error) => emit({ ev: "error", message: String(error) }));
  await page.exposeFunction("signalFishEmit", emit);
  await page.evaluate(installPeer);
  emit({ ev: "ready" });

  for await (const line of createInterface({ input: process.stdin })) {
    if (line.trim() === "") {
      continue;
    }
    const command = JSON.parse(line);
    if (command.op === "quit") {
      break;
    }
    try {
      await page.evaluate((next) => window.signalFishHandle(next), command);
    } catch (error) {
      emit({ ev: "error", message: `${command.op}: ${error.message ?? error}` });
    }
  }
} finally {
  await browser.close();
}
