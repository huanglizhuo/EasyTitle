// The one subtitle session: which tab it follows, which frame's video, what the host was told.
import "./pick.js";

const FATAL = { MODEL_MISSING: "model", UNSUPPORTED_MEDIA: "unsupported", ENGINE_FAILED: "engine" };
const PAUSE_MS = 5 * 60 * 1000;

export function createSessions(env) {
  let active = null; // {tabId, phase, session, port, config, preparedMs, behind, language, noTranslate, plain, pausedAt}
  let current = null; // the tab the user is looking at
  const looking = new Map(); // tabId -> {list, force, done} while its frames answer
  const notes = new Map(); // tabId -> why it has no subtitles

  function stop(tellContent = true, problem) {
    if (!active?.session) return;
    env.send({ type: "stop", session: active.session });
    if (tellContent) active.port.postMessage(problem ? { type: "end", problem } : { type: "end" });
    active.session = active.port = null;
  }

  function end(reason) {
    if (!active) return;
    // The page remembers these two, or the same video would be restarted in a loop.
    stop(true, reason === "engine" || reason === "unsupported" ? reason : undefined);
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

  const searching = (tabId) => active?.tabId === tabId && !active.session;

  function look(tabId, force) {
    const running = looking.get(tabId);
    if (running) {
      running.force ||= force;
      return running.done;
    }
    const entry = { list: [], force };
    looking.set(tabId, entry);
    return (entry.done = collect(tabId, entry));
  }

  async function collect(tabId, entry) {
    const reachable = await env.probe(tabId);
    if (reachable) await env.wait(250);
    await env.loaded;
    looking.delete(tabId);
    const used = begin(tabId, reachable, entry);
    for (const other of entry.list) if (other !== used) other.port.disconnect();
    env.changed();
  }

  // Returns the candidate that now has the session, if any. Another tab's session is only
  // stopped once this one can really start.
  function begin(tabId, reachable, { list, force }) {
    const { enabled, asr, source, target, mode } = env.settings();
    if (!enabled || (tabId !== current && !searching(tabId))) return;
    notes.delete(tabId);
    if (!reachable) return void notes.set(tabId, "reload");
    const chosen = EasyPick.video(list);
    if (!chosen) return void (force && notes.set(tabId, "novideo"));
    // Muted autoplay previews must not load the engines.
    if (!force && !chosen.loud) return;
    const retry = force && chosen.problem === "engine";
    const problem = (!retry && chosen.problem) || (env.missing(asr, mode) && "model");
    if (problem) {
      notes.set(tabId, problem);
      if (searching(tabId)) active = null;
      return;
    }
    // Before the new session exists: connecting drops the old host, and with it any session.
    if (!env.host(force)) return;
    end();
    active = { tabId, phase: "waiting", preparedMs: null, behind: false, session: env.uuid(), port: chosen.port };
    Object.assign(active, { config: { asr, source, target, mode }, language: null, noTranslate: false, plain: false, pausedAt: null });
    env.send({ type: "start", session: active.session, source, target, mode, asr, durationMs: chosen.durationMs });
    chosen.port.postMessage({ type: "start" });
    return chosen;
  }

  // The video went away; its tab may be in the background with a playlist moving on.
  async function lost() {
    stop(false);
    set("searching");
    const mine = active;
    for (let attempt = 0; attempt < 10; attempt++) {
      if (attempt) await env.wait(1000);
      if (active !== mine) return;
      await look(mine.tabId, false);
    }
    if (active !== mine) return;
    notes.delete(mine.tabId);
    active = null;
    env.changed();
  }

  return {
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
    follow(tabId, force = false) {
      current = tabId;
      if (tabId === null || (active?.tabId === tabId && active.session)) return;
      return look(tabId, force);
    },
    off() {
      end();
      notes.clear();
      env.changed();
    },
    close(tabId) {
      if (current === tabId) current = null;
      notes.delete(tabId);
      if (active?.tabId === tabId) end();
      else env.changed();
    },
    candidate(port, msg) {
      const entry = looking.get(port.sender.tab.id);
      if (!entry) return port.disconnect();
      const { area, playing, loud, problem, durationMs } = msg;
      entry.list.push({ port, area, playing, loud, problem, durationMs });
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
        if (!paused) active.pausedAt = null;
        // A forgotten tab must not keep the engines in memory all day; pressing play starts again.
        else if (env.now() - (active.pausedAt ??= env.now()) >= PAUSE_MS) end();
      } else if (msg.type === "gone") {
        lost();
      } else if (msg.type === "problem") {
        stop(false);
        end(msg.problem);
      }
    },
    contentGone(port) {
      for (const { list } of looking.values()) {
        const at = list.findIndex((c) => c.port === port);
        if (at >= 0) list.splice(at, 1);
      }
      if (port === active?.port) lost();
    },
    fromHost(msg) {
      if (!active || (msg.session !== undefined && msg.session !== active.session)) return;
      if (msg.type === "error") {
        if (FATAL[msg.code]) end(FATAL[msg.code]);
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
      end(active?.session ? "host" : undefined);
    },
  };
}
