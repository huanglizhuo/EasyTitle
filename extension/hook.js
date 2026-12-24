// MAIN world. Keeps a bounded copy of what the player appends, and hands it to
// content.js only after content.js asks. A failure here must never reach the player.
(() => {
  const KEEP = 16 << 20;
  const PIECE = 1 << 20;
  const INIT_MAX = 4 << 20;
  const post = window.postMessage.bind(window);
  const sources = new WeakMap(); // MediaSource -> {recs}
  const buffers = new WeakMap(); // SourceBuffer -> rec
  const urls = new Map(); // blob URL -> WeakRef(MediaSource)
  const guarded = []; // WeakRefs of media elements that got MediaKeys or raised `encrypted`
  let capture = null;
  let streams = 0;

  const join = (parts) => {
    const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
    let at = 0;
    for (const p of parts) {
      out.set(p, at);
      at += p.length;
    }
    return out;
  };
  const same = (a, b) => a?.length === b.length && a.every((v, i) => v === b[i]);

  // Size and type of the MP4 box or EBML element starting in `h`; null while incomplete.
  function header(h, webm) {
    const int = (from, to) => h.slice(from, to).reduce((n, b) => n * 256 + b, 0);
    if (!webm) {
      if (h.length < 8) return null;
      const type = String.fromCharCode(...h.slice(4, 8));
      let size = int(0, 4);
      if (size === 1) {
        if (h.length < 16) return null;
        size = int(8, 16);
      }
      if (size < h.length) throw new Error("box size");
      return { type, size, init: type === "ftyp" || type === "moov", boundary: type === "moof" || type === "styp" || type === "sidx" };
    }
    const width = (b) => Math.clz32(b) - 23;
    const idLength = width(h[0]);
    if (idLength > 4) throw new Error("element id");
    if (h.length <= idLength) return null;
    const sizeLength = width(h[idLength]);
    if (sizeLength > 8) throw new Error("element size");
    if (h.length < idLength + sizeLength) return null;
    const type = int(0, idLength);
    // Segment and Cluster are entered rather than skipped, so their unknown sizes do not matter.
    const open = type === 0x18538067 || type === 0x1f43b675;
    const mask = 0xff >> sizeLength;
    const unknown = (h[idLength] & mask) === mask && h.slice(idLength + 1).every((b) => b === 0xff);
    if (unknown && !open) throw new Error("unknown size");
    const value = (h[idLength] & mask) * 256 ** (sizeLength - 1) + int(idLength + 1);
    return { type, size: open ? h.length : h.length + value, init: type === 0x1a45dfa3, boundary: type === 0x1f43b675 };
  }

  function reset(rec) {
    rec.head = [];
    rec.skip = 0;
    rec.parts = null; // init segment being collected
    rec.type = null;
    rec.run = null;
    rec.broken = false;
  }

  function finishInit(rec) {
    const init = join(rec.parts);
    rec.parts = null;
    // A repeated identical init keeps the same object, and so the same stream.
    if (!same(rec.init, init)) rec.init = init;
  }

  // Splits appended bytes into init segment and media, cutting media at fragment boundaries.
  function parse(rec, data) {
    const out = [];
    let piece = null;
    const emit = (bytes, boundary) => {
      if (rec.parts) {
        rec.parts.push(bytes);
        if (rec.parts.reduce((n, p) => n + p.length, 0) > INIT_MAX) throw new Error("init too large");
        piece = null;
        return;
      }
      if (!piece || boundary) out.push((piece = { parts: [], boundary }));
      piece.parts.push(bytes);
    };
    const ended = () => {
      if (rec.skip === 0 && rec.type === "moov" && rec.parts) {
        finishInit(rec);
        piece = null;
      }
    };
    for (let i = 0; i < data.length; ) {
      if (rec.skip > 0) {
        const n = Math.min(rec.skip, data.length - i);
        emit(data.subarray(i, i + n), false);
        rec.skip -= n;
        i += n;
        ended();
        continue;
      }
      rec.head.push(data[i++]);
      const h = header(rec.head, rec.webm);
      if (!h) continue;
      if (h.init && (h.type !== "moov" || !rec.parts)) rec.parts = [];
      if (h.boundary && rec.parts) finishInit(rec);
      rec.type = h.type;
      rec.skip = h.size - rec.head.length;
      emit(new Uint8Array(rec.head), h.boundary);
      rec.head = [];
      ended();
    }
    return out.map((p) => ({ data: join(p.parts), boundary: p.boundary }));
  }

  function setMime(rec, mime) {
    const [type, params = ""] = String(mime).toLowerCase().split(/;(.*)/s);
    rec.webm = type.trim().endsWith("/webm");
    rec.supported = rec.webm || type.trim().endsWith("/mp4");
    rec.kind = type.startsWith("audio/")
      ? "audio"
      : !params.includes("codecs") || /mp4a|opus|vorbis|flac|ac-3|ec-3|mp3/.test(params)
        ? "muxed"
        : null;
    rec.init = null;
    reset(rec);
  }

  function chosen(state) {
    const audio = state.recs.filter((r) => r.kind === "audio");
    return audio.length ? audio : state.recs.filter((r) => r.kind === "muxed");
  }

  const tell = (state) => post({ easytitle: "hook", type: "state", state }, "*");

  function forward(run, bytes, init) {
    for (let at = 0; at < bytes.length; at += PIECE) {
      const data = bytes.slice(at, at + PIECE).buffer;
      post({ easytitle: "hook", type: "media", stream: run.stream, seq: run.seq++, offsetMs: run.offset, init, data }, "*", [data]);
    }
  }

  // A stream starts at a fragment boundary, which also trims what eviction cut in half.
  function send(run, piece) {
    if (!run.stream) {
      if (!piece.boundary) return;
      run.stream = ++streams;
      run.seq = 0;
      forward(run, run.init, true);
    }
    forward(run, piece.data, false);
  }

  function evict(rec) {
    while (rec.bytes > KEEP && rec.runs.length) {
      const run = rec.runs[0];
      if (run.pieces.length) rec.bytes -= run.pieces.shift().data.length;
      if (!run.pieces.length) rec.runs.shift();
    }
  }

  function append(rec, data, offset) {
    const live = () => capture === rec.state && chosen(capture).includes(rec);
    let pieces;
    try {
      pieces = parse(rec, data);
    } catch {
      rec.broken = true;
      if (live()) tell("unsupported");
      return;
    }
    for (const piece of pieces) {
      let run = rec.run;
      if (!run || run.offset !== offset || run.init !== rec.init) {
        if (!piece.boundary || !rec.init) continue;
        run = rec.run = { init: rec.init, offset, pieces: [], stream: 0, seq: 0 };
        rec.runs.push(run);
      } else if (!rec.runs.includes(run)) {
        rec.runs.push(run);
      }
      run.pieces.push(piece);
      rec.bytes += piece.data.length;
      if (live()) send(run, piece);
    }
    evict(rec);
  }

  function replay(state) {
    capture = state;
    if (!state) return tell("unknown");
    if (isProtected(state)) return tell("drm");
    const recs = chosen(state);
    if (recs.some((r) => !r.supported || r.broken || r.sequence)) return tell("unsupported");
    tell("ok");
    for (const rec of recs) {
      for (const run of rec.runs) {
        run.stream = 0;
        for (const piece of run.pieces) send(run, piece);
      }
    }
  }

  const stateFor = (element) => sources.get(urls.get(element.currentSrc || element.src)?.deref());

  // Looked up on each use, because a player may attach its keys before its source.
  function isProtected(state) {
    state.drm ||= guarded.some((ref) => ref.deref() && stateFor(ref.deref()) === state);
    if (state.drm) {
      for (const rec of state.recs) {
        rec.runs = [];
        rec.bytes = 0;
        rec.init = null;
        reset(rec);
      }
    }
    return state.drm;
  }

  function guard(element) {
    if (!guarded.some((ref) => ref.deref() === element)) guarded.push(new WeakRef(element));
    const state = stateFor(element);
    if (state && isProtected(state) && capture === state) tell("drm");
  }

  window.addEventListener("message", (event) => {
    let asked = false;
    try {
      const msg = event.data;
      if (event.source !== window || msg?.easytitle !== "content") return;
      if (msg.cmd === "stop") capture = null;
      else if (msg.cmd === "capture") {
        asked = true;
        replay(sources.get(urls.get(msg.url)?.deref()) ?? null);
      }
    } catch {
      // Say so, or the popup would wait for audio that can never come.
      if (asked) tell("unsupported");
    }
  });

  function wrap(object, name, around) {
    const original = object[name];
    if (original) object[name] = around(original);
  }

  function stateOf(source) {
    let state = sources.get(source);
    if (!state) {
      sources.set(source, (state = { recs: [] }));
      source.addEventListener("sourceclose", () => (state.recs = []));
    }
    return state;
  }

  wrap(URL, "createObjectURL", (original) => function (object) {
    const url = original.apply(this, arguments);
    try {
      if (object instanceof MediaSource) {
        for (const [key, ref] of urls) if (!ref.deref()) urls.delete(key);
        urls.set(url, new WeakRef(object));
        stateOf(object);
      }
    } catch {}
    return url;
  });

  if (globalThis.HTMLMediaElement) {
    wrap(HTMLMediaElement.prototype, "setMediaKeys", (original) => function (keys) {
      const result = original.apply(this, arguments);
      try {
        if (keys) guard(this);
      } catch {}
      return result;
    });
    document.addEventListener("encrypted", (event) => {
      try {
        guard(event.target);
      } catch {}
    }, true);
  }

  wrap(MediaSource.prototype, "addSourceBuffer", (original) => function (mime) {
    const buffer = original.apply(this, arguments);
    try {
      const state = stateOf(this);
      const live = Array.from(this.sourceBuffers);
      state.recs = state.recs.filter((r) => live.includes(r.buffer.deref()));
      const rec = { state, buffer: new WeakRef(buffer), runs: [], bytes: 0, sequence: false };
      setMime(rec, mime);
      buffers.set(buffer, rec); // kept even when video-only: changeType may give it audio
      if (rec.kind) state.recs.push(rec);
    } catch {}
    return buffer;
  });

  wrap(SourceBuffer.prototype, "changeType", (original) => function (mime) {
    const result = original.apply(this, arguments);
    try {
      const rec = buffers.get(this);
      if (rec) {
        setMime(rec, mime);
        if (rec.kind && !rec.state.recs.includes(rec)) rec.state.recs.push(rec);
      }
    } catch {}
    return result;
  });

  wrap(SourceBuffer.prototype, "abort", (original) => function () {
    const result = original.apply(this, arguments);
    try {
      const rec = buffers.get(this);
      if (rec) reset(rec);
    } catch {}
    return result;
  });

  wrap(SourceBuffer.prototype, "appendBuffer", (original) => function (data) {
    // Copy before the call, commit after it: a rejected append (QuotaExceededError) is retried by players.
    let commit = null;
    try {
      const rec = buffers.get(this);
      if (rec?.kind && !rec.broken && !isProtected(rec.state)) {
        if (this.mode === "sequence") {
          rec.sequence = true;
          if (capture === rec.state && chosen(capture).includes(rec)) tell("unsupported");
        } else if (rec.supported) {
          const view = ArrayBuffer.isView(data)
            ? new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
            : new Uint8Array(data);
          const copy = view.slice();
          const offset = this.timestampOffset * 1000;
          commit = () => append(rec, copy, offset);
        }
      }
    } catch {}
    const result = original.apply(this, arguments);
    try {
      commit?.();
    } catch {}
    return result;
  });
})();
