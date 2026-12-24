// The one subtitle session: which tab is on, which frame's video it follows, what the host was told.
import "./pick.js";

const FATAL = { MODEL_MISSING: "model", UNSUPPORTED_MEDIA: "unsupported", ENGINE_FAILED: "engine" };

export function createSessions(env) {
  let active = null; // {tabId, phase, session, port, config, preparedMs, behind, language, noTranslate, plain}
  let collecting = null; // {tabId, list}
  const notes = new Map(); // tabId -> why it was switched off

  function stop(tellContent = true) {
    if (!active?.session) return;
    env.send({ type: "stop", session: active.session });
    if (tellContent) active.port.postMessage({ type: "end" });
    active.session = active.port = null;
  }

  function off(reason) {
    if (!active) return;
    stop();
    if (reason) notes.set(active.tabId, reason);
    active = null;
    env.changed();
  }

  function set(phase, preparedMs = null, behind = false) {
    if (active.phase === phase && active.preparedMs === preparedMs && active.behind === behind) return;
    Object.assign(active, { phase, preparedMs, behind });
    env.changed();
  }

  // Nothing to translate (same language) or no translator: the overlay shows the original in every mode.
  function display() {
    const plain = active.noTranslate || active.language === active.config.target;
    if (plain === active.plain) return;
    active.plain = plain;
    active.port.postMessage({ type: "display", plain });
  }

  // Brings the running session up to date with the settings. A model that is not there yet is not
  // announced: the host would end the session with MODEL_MISSING.
  function sync() {
    if (!active?.session) return;
    const want = env.settings();
    const have = active.config;
    const ready = env.ready(want.asr, want.mode);
    const changes = {};
    for (const key of ["source", "target"]) if (want[key] !== have[key]) changes[key] = want[key];
    if (ready && want.asr !== have.asr) changes.asr = want.asr;
    const needsMt = have.mode === "original" && want.mode !== "original";
    if (want.mode !== have.mode && (ready || !needsMt)) changes.mode = want.mode;
    if (!Object.keys(changes).length) return;
    env.send({ type: "configure", session: active.session, ...changes });
    Object.assign(have, changes);
    display();
  }

  async function probe() {
    if (!active || active.session || collecting) return;
    const target = active;
    const list = [];
    collecting = { tabId: target.tabId, list };
    const reachable = await env.probe(target.tabId);
    if (reachable) await env.wait(250);
    await env.loaded;
    collecting = null;
    const chosen = active === target ? EasyPick.video(list) : null;
    for (const other of list) if (other !== chosen) other.port.disconnect();
    if (active !== target) return probe();
    if (!chosen) return set(reachable ? "novideo" : "reload");
    if (chosen.problem) {
      chosen.port.disconnect();
      return set(chosen.problem);
    }
    active.session = env.uuid();
    active.port = chosen.port;
    const { asr, source, target: into, mode } = env.settings();
    Object.assign(active, { config: { asr, source, target: into, mode }, language: null, noTranslate: false, plain: false });
    env.send({ type: "start", session: active.session, source, target: into, mode, asr, durationMs: chosen.durationMs });
    chosen.port.postMessage({ type: "start" });
    set("waiting");
  }

  return {
    probe,
    sync,
    state: () => ({
      active: active && {
        tabId: active.tabId,
        phase: active.phase,
        preparedMs: active.preparedMs,
        behind: active.behind,
        noTranslate: Boolean(active.session && active.noTranslate),
      },
      notes: Object.fromEntries(notes),
    }),
    enable(tabId) {
      if (active?.tabId === tabId) return;
      off("moved");
      notes.delete(tabId);
      active = { tabId, phase: "searching", session: null, port: null };
      env.changed();
      return probe();
    },
    disable(tabId) {
      notes.delete(tabId);
      if (active?.tabId === tabId) off();
      else env.changed();
    },
    candidate(port, msg) {
      if (port.sender.tab.id !== collecting?.tabId) return port.disconnect();
      collecting.list.push({ port, area: msg.area, playing: msg.playing, problem: msg.problem, durationMs: msg.durationMs });
    },
    fromContent(port, msg) {
      if (port !== active?.port) return;
      const { session } = active;
      if (msg.type === "media") {
        const { stream, seq, offsetMs, init, data } = msg;
        env.send({ type: "media", session, stream, seq, offsetMs, init, data });
      } else if (msg.type === "playback") {
        const { mediaMs, rate, paused } = msg;
        env.send({ type: "playback", session, mediaMs, rate, paused });
      } else if (msg.type === "gone") {
        stop(false);
        set("searching");
      } else if (msg.type === "problem") {
        stop(false);
        set(msg.problem);
      }
    },
    contentGone(port) {
      const at = collecting?.list.findIndex((c) => c.port === port) ?? -1;
      if (at >= 0) collecting.list.splice(at, 1);
      if (port !== active?.port) return;
      stop(false);
      set("searching");
    },
    fromHost(msg) {
      if (!active || (msg.session !== undefined && msg.session !== active.session)) return;
      if (msg.type === "error") {
        if (FATAL[msg.code]) off(FATAL[msg.code]);
        else if (msg.code === "TRANSLATE_FAILED" && active.session) {
          active.noTranslate = true;
          display();
          env.changed();
        }
        return;
      }
      if (!active.session || msg.session !== active.session) return;
      if (msg.type === "status") {
        active.language = msg.language ?? null;
        display();
        set(msg.phase, msg.preparedMs ?? null, Boolean(msg.behind));
      }
      else if (msg.type === "cues") active.port.postMessage({ type: "cues", from: msg.from, to: msg.to, cues: msg.cues });
      else if (msg.type === "resend") active.port.postMessage({ type: "replay" });
    },
    hostGone() {
      off("host");
    },
  };
}
