// The one subtitle session: which tab it follows, which frame's video, what the host was told.
import "./pick.js";
import "./cues.js";

const FATAL = { MODEL_MISSING: "model", UNSUPPORTED_MEDIA: "unsupported", ENGINE_FAILED: "engine" };
const PAUSE_MS = 5 * 60 * 1000;
const REOPENABLE = ["engine", "off", "same"]; // what a forced start overrides
const MAX_CUES = 20000; // per `cues` message, the host's limit
const MAX_CHARS = 4e6; // of text per message; the host reads at most 64 MiB
const MAX_MS = 100 * 60 * 60 * 1000;
const MAX_PIECE = Math.ceil((1 << 20) / 3) * 4; // base64 of the largest piece record.js sends
const VIDEOS = 50; // whose subtitles stay in memory

// Cues for from..to as messages with adjoining ranges, each small enough for the host.
export function pieces(from, to, cues) {
  const out = [];
  let size = 0;
  let piece = { from, to, cues: [] };
  for (const cue of cues) {
    const last = piece.cues.at(-1);
    const full = piece.cues.length >= MAX_CUES || size >= MAX_CHARS;
    // ponytail: cues sharing one start cannot be split; over 20 000 of them the host rejects the message.
    if (last && full && cue.startMs > last.startMs) {
      out.push({ ...piece, to: cue.startMs });
      piece = { from: cue.startMs, to, cues: [] };
      size = 0;
    }
    piece.cues.push(cue);
    size += cue.text.length + (cue.translation?.length ?? 0);
  }
  out.push(piece);
  return out;
}

// Union of [from, to] ranges.
function merge(ranges) {
  const out = [];
  for (const [a, b] of [...ranges].sort((x, y) => x[0] - y[0])) {
    const last = out.at(-1);
    if (last && a <= last[1]) last[1] = Math.max(last[1], b);
    else if (b > a) out.push([a, b]);
  }
  return out;
}

// What the in-player button shows while a session runs.
export function buttonState(phase, preparedMs, behind) {
  if (behind) return "behind";
  return preparedMs === null && phase !== "idle" ? "preparing" : "on";
}

export function createSessions(env) {
  let active = null; // {tabId, phase, session, port, config, preparedMs, behind, shown, keep, language, noTranslate, plain, pausedAt}
  let current = null; // the tab the user is looking at
  const looking = new Map(); // tabId -> {list, force, done} while its frames answer
  const notes = new Map(); // tabId -> why it has no subtitles
  let writes = Promise.resolve(); // storage is read and written in order

  // env.store is chrome.storage.session: memory only, gone with the browser.
  function queue(job) {
    if (!env.store) return Promise.resolve();
    return (writes = writes.then(job).catch(() => {}));
  }

  function remember({ key, config, store, processed, language }) {
    const record = { cues: store.all, processed, language, ...config, at: env.now() };
    queue(async () => {
      try {
        await env.store.set({ [key]: record });
      } catch {
        await env.store.clear(); // full: start over, once
        await env.store.set({ [key]: record });
      }
      const kept = Object.entries(await env.store.get(null)).filter(([name]) => name.startsWith("cues:"));
      const old = kept.sort((a, b) => b[1].at - a[1].at).slice(VIDEOS).map(([name]) => name);
      if (old.length) await env.store.remove(old);
    });
  }

  const forget = (tabId) =>
    queue(async () => {
      const names = Object.keys(await env.store.get(null)).filter((name) => name.startsWith(`cues:${tabId}:`));
      if (names.length) await env.store.remove(names);
    });

  // Hands the host cues it need not recognise. It sends them back, which puts them on the page.
  function give(from, to, cues, language) {
    for (const piece of pieces(from, to, cues)) {
      env.send({ type: "cues", session: active.session, ...piece, ...(language && { language }) });
    }
  }

  // What this video was given before, straight after `start`.
  async function recall(mine) {
    let record;
    await queue(async () => (record = (await env.store.get(mine.key))[mine.key]));
    if (!record || active !== mine || !mine.session) return;
    // A new video language usually means the old one gave wrong words.
    if (record.source !== mine.config.source) return void queue(() => env.store.remove(mine.key));
    const cues =
      record.target === mine.config.target ? record.cues : record.cues.map(({ translation, ...cue }) => cue);
    mine.store.replace(0, Infinity, cues);
    mine.processed = record.processed;
    for (const [from, to] of record.processed) {
      give(from, to, mine.store.all.filter((c) => c.startMs >= from && c.startMs < to), record.language);
    }
  }

  // The page is told to begin once the host's abilities are known and the kept cues are on their way.
  async function prepare(mine, port) {
    let can = env.cues?.() ?? false;
    if (typeof can !== "boolean") can = await can;
    if (can && mine.key && env.store) await recall(mine);
    if (mine.port !== port) return;
    mine.tracks = can && !mine.tab && Boolean(mine.config.platform);
    port.postMessage({ type: "start", ...(mine.tracks && { tracks: true }), ...(mine.tab && { tab: true }) });
  }

  function stop(tellContent = true, problem) {
    if (!active?.session) return;
    if (active.tab) env.tab.close();
    env.send({ type: "stop", session: active.session });
    // Track cues are read again from the page; only recognised ones are worth keeping.
    if (active.key && !active.track) {
      const { key } = active;
      if (active.stale) queue(() => env.store.remove(key));
      else if (active.processed.length) remember(active);
    }
    if (tellContent) active.port.postMessage(problem ? { type: "end", problem } : { type: "end" });
    active.session = active.port = null;
  }

  function end(reason) {
    if (!active) return;
    // With a reason the page keeps the button; a blocked site gets nothing at all.
    stop(true, reason === "site" ? undefined : reason);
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
    // Which track is read depends on these, so the session starts over.
    const retrack = active.track && (want.source !== have.source || want.target !== have.target);
    if (want.platform !== have.platform || retrack) {
      stop();
      return void lost(true);
    }
    const ready = env.ready(want.asr, want.mode);
    const changes = {};
    for (const key of ["source", "target"]) if (want[key] !== have[key]) changes[key] = want[key];
    if (ready && want.asr !== have.asr) changes.asr = want.asr;
    const needsMt = have.mode === "original" && want.mode !== "original";
    if (want.mode !== have.mode && (ready || !needsMt)) changes.mode = want.mode;
    if (!Object.keys(changes).length) return;
    env.send({ type: "configure", session: active.session, ...changes });
    Object.assign(have, changes);
    // What is kept must not claim to be in a language it is not in.
    if (changes.source) active.stale = true;
    if (changes.target) for (const cue of active.store.all) delete cue.translation;
    display();
  }

  // Chrome hands out a tab's sound only where the user has invoked the extension; see tabaudio.js.
  async function openTab(mine, port) {
    const ok = await env.tab.open(mine.tabId, mine.session);
    if (active !== mine || !mine.session) return; // stopped meanwhile: the close is already queued
    if (!ok) return end("invoke");
    mine.url = await env.url(mine.tabId);
    if (active === mine && mine.session) await prepare(mine, port);
  }

  const searching = (tabId) => active?.tabId === tabId && !active.session;

  function look(tabId, force) {
    const running = looking.get(tabId);
    if (running) {
      // "tab" and "user" (clicks) outrank true (the master switch), which outranks false.
      if (force === "tab" || (force === "user" && running.force !== "tab")) running.force = force;
      else running.force ||= force;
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
    const site = await env.site(tabId);
    looking.delete(tabId);
    const used = begin(tabId, reachable, site, entry);
    for (const other of entry.list) if (other !== used) other.port.disconnect();
    env.changed();
    if (used) await active?.starting;
  }

  // Returns the candidate that now has the session, if any. Another tab's session is only
  // stopped once this one can really start.
  function begin(tabId, reachable, site, { list, force }) {
    const { enabled, asr, source, target, mode, platform, blockedSites } = env.settings();
    if (!enabled || (tabId !== current && !searching(tabId))) return;
    notes.delete(tabId);
    const skip = (note) => {
      notes.set(tabId, note);
      if (searching(tabId)) active = null;
    };
    if (!force && blockedSites.includes(site)) return skip("site");
    if (!reachable) return void notes.set(tabId, "reload");
    const chosen = EasyPick.video(list);
    if (!chosen) return void (force && notes.set(tabId, "novideo"));
    // Muted autoplay previews must not load the engines.
    // The panel still says why a paused video has none.
    if (!force && !chosen.loud) {
      return void (["off", "same", "tab", "invoke"].includes(chosen.problem) && notes.set(tabId, chosen.problem));
    }
    // Said before collect() disconnects the port, so the page can show why.
    const tell = (problem) => chosen.port.postMessage({ type: "end", problem });
    const retry = force && REOPENABLE.includes(chosen.problem);
    // A video whose sound cannot be read may still carry its own subtitles.
    const readable = chosen.problem === "unsupported" && chosen.track && platform;
    // The tab's sound only on the click that asked for it, and never with protected video on the page.
    const tabbed = force === "tab" && ["tab", "invoke"].includes(chosen.problem);
    const problem =
      (tabbed && list.some((c) => c.protected) && "drm") ||
      (!retry && !readable && !tabbed && chosen.problem) ||
      (env.missing(asr, mode) && "model");
    if (problem) {
      skip(problem);
      return void tell(problem);
    }
    // Before the new session exists: connecting drops the old host, and with it any session.
    if (!env.host(force)) return void tell("host");
    end();
    active = { tabId, phase: "waiting", preparedMs: null, behind: false, session: env.uuid(), port: chosen.port };
    // Asking again after "same" means: show it anyway.
    Object.assign(active, { shown: "preparing", keep: force === "user" && chosen.problem === "same" });
    Object.assign(active, { config: { asr, source, target, mode, platform }, language: null, noTranslate: false, plain: false, pausedAt: null });
    // Live streams have no length to tell them apart by, so nothing of theirs is kept.
    const { page, durationMs } = chosen;
    const key =
      typeof page === "string" && page.length <= 2000 && /^https?:/.test(page) && Number.isFinite(durationMs) && durationMs > 0
        ? `cues:${tabId}:${Math.round(durationMs / 1000)}:${page}`
        : null;
    Object.assign(active, { key, store: EasyCues(), processed: [], tracks: false, track: false, stale: false });
    Object.assign(active, { tab: tabbed, live: tabbed });
    // `live` also goes to the host where the sound can only be recorded; "recording" covers the rest.
    const live = tabbed || (chosen.record === true && !(chosen.track && platform));
    env.send({ type: "start", session: active.session, source, target, mode, asr, durationMs: chosen.durationMs, ...(live && { live }) });
    active.starting = (tabbed ? openTab : prepare)(active, chosen.port);
    return chosen;
  }

  // The video went away; its tab may be in the background with a playlist moving on.
  async function lost(force = false) {
    stop(false);
    set("searching");
    const mine = active;
    for (let attempt = 0; attempt < 10; attempt++) {
      if (attempt) await env.wait(1000);
      if (active !== mine) return;
      await look(mine.tabId, force);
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
        ...(active.live && { live: true }),
        noTranslate: Boolean(active.session && active.noTranslate),
        ...(active.track && { source: "track" }),
      },
      notes: Object.fromEntries(notes),
    }),
    follow(tabId, force = false) {
      current = tabId;
      // A tab's sound is never taken along to another tab.
      if (active?.tab && active.tabId !== tabId) end("tab");
      if (tabId === null || (active?.tabId === tabId && active.session)) return;
      return look(tabId, force);
    },
    // The keyboard shortcut: bilingual → translation → off → bilingual. Returns what is left to the caller.
    cycle(tabId) {
      if (active?.tabId !== tabId || !active.session) {
        // ponytail: "off" is remembered by the note only; after a worker restart the old mode comes back.
        // The shortcut is an invocation of the extension, so the tab's sound may be asked for.
        const tab = ["tab", "invoke"].includes(notes.get(tabId));
        return { start: true, mode: notes.get(tabId) === "off" ? "bilingual" : undefined, ...(tab && { tab }) };
      }
      const { mode } = env.settings();
      if (mode === "translation") {
        active.port.postMessage({ type: "off" }); // the page ends it, as its own button does
        return {};
      }
      return { mode: mode === "bilingual" ? "translation" : "bilingual" };
    },
    // Sites the user has just blocked.
    async block(sites) {
      const mine = active;
      if (mine && sites.includes(await env.site(mine.tabId)) && active === mine) end("site");
    },
    off() {
      end();
      notes.clear();
      queue(() => env.store.clear());
      env.changed();
    },
    close(tabId) {
      if (current === tabId) current = null;
      notes.delete(tabId);
      if (active?.tabId === tabId) end();
      else env.changed();
      forget(tabId);
    },
    // The tab went to another address, or a protected video turned up in it.
    moved(tabId, url) {
      if (active?.tab && active.tabId === tabId && url.split("#")[0] !== active.url?.split("#")[0]) end("tab");
    },
    protect(tabId) {
      if (active?.tab && active.tabId === tabId) end("drm");
    },
    // From the offscreen page.
    fromTab(msg) {
      if (!active?.tab || !active.session || msg.session !== active.session) return;
      if (msg.type === "ended") return end("tab");
      const { type, stream, seq, offsetMs, init, data } = msg;
      const ok =
        type === "media" && Number.isSafeInteger(stream) && stream > 0 && Number.isSafeInteger(seq) && seq >= 0 &&
        Number.isFinite(offsetMs) && Math.abs(offsetMs) < 1e12 && typeof init === "boolean" &&
        typeof data === "string" && data.length > 0 && data.length <= MAX_PIECE;
      if (ok) env.send({ type, session: active.session, stream, seq, offsetMs, init, data });
    },
    candidate(port, msg) {
      const entry = looking.get(port.sender.tab.id);
      if (!entry) return port.disconnect();
      const { area, playing, loud, problem, durationMs, page, track, record } = msg;
      entry.list.push({ port, area, playing, loud, problem, durationMs, page, track, record, protected: msg.protected === true });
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
      } else if (msg.type === "tracks") {
        const { to, language, cues } = msg;
        const ok =
          active.tracks && Number.isFinite(to) && to > 0 && to <= MAX_MS && Array.isArray(cues) && cues.length <= MAX_CUES &&
          cues.every((c) => typeof c?.text === "string" && Number.isFinite(c.startMs) && Number.isFinite(c.endMs));
        if (!ok) return;
        if (!active.track) {
          active.track = true;
          env.changed();
        }
        give(0, to, cues, /^[a-z]{2,3}$/.test(language) ? language : undefined);
      } else if (msg.type === "recording") {
        if (active.live) return;
        active.live = true;
        set(active.phase, active.preparedMs);
        env.changed();
      } else if (msg.type === "record") {
        const { on, offsetMs, at } = msg;
        if (!active.tab || typeof on !== "boolean") return;
        if (!on) env.tab.record(false);
        else if (Number.isFinite(offsetMs) && Math.abs(offsetMs) < 1e12 && Number.isFinite(at)) env.tab.record(true, offsetMs, at);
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
        if (msg.processed) active.processed = merge([...active.processed, ...msg.processed]);
        const { config, keep } = active;
        // Nothing to translate. A hand-picked source or "original only" is what the user wants to read.
        if (!keep && config.source === "auto" && config.mode !== "original" && active.language === config.target) return end("same");
        display();
        // Recorded sound is always behind; saying so would only alarm.
        set(msg.phase, msg.preparedMs ?? null, !active.live && Boolean(msg.behind));
        const state = buttonState(active.phase, active.preparedMs, active.behind);
        if (state !== active.shown) active.port.postMessage({ type: "state", state: (active.shown = state) });
      }
      else if (msg.type === "cues") {
        active.store.replace(msg.from, msg.to, msg.cues);
        active.port.postMessage({ type: "cues", from: msg.from, to: msg.to, cues: msg.cues });
      }
      else if (msg.type === "resend") active.port.postMessage({ type: "replay" });
    },
    hostGone() {
      end(active?.session ? "host" : undefined);
    },
  };
}
