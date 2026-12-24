// Draws cues over one video. destroy() leaves the page as it was.
(() => {
  // The translation slot has a fixed height (two lines), so its arrival moves nothing.
  const CSS = `
    .box { display: flex; flex-direction: column; align-items: center; }
    .box.flip { flex-direction: column-reverse; }
    .line { display: flex; flex-direction: column; justify-content: flex-end; align-items: center; max-width: 100%; }
    .flip .line { justify-content: flex-start; }
    .line.reserve { height: 2.8em; }
    span { display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: 2; overflow: hidden;
      white-space: pre-line; text-align: center; line-height: 1.35; padding: 0.05em 0.4em; border-radius: 0.2em;
      font-family: system-ui, sans-serif; color: #fff; background: var(--shade); text-shadow: 0 0 2px #000, 0 0 3px #000; }
    span:empty { display: none; }`;
  const SCALE = { small: 0.8, medium: 1, large: 1.3 };

  globalThis.EasyOverlay = (video, settings) => {
    const cues = EasyCues();
    const abort = new AbortController();
    const host = document.createElement("div");
    host.popover = "manual";
    host.style.cssText = [
      "all:initial", "display:block", "position:fixed", "margin:0", "padding:0", "border:0", "background:none",
      "inset:auto", "overflow:visible", "pointer-events:none", "transform:translateY(-100%)", "z-index:2147483647",
    ].map((rule) => rule + "!important").join(";");
    const root = host.attachShadow({ mode: "closed" });
    const sheet = new CSSStyleSheet();
    sheet.replaceSync(CSS);
    root.adoptedStyleSheets = [sheet];
    const el = (tag, className) => Object.assign(document.createElement(tag), { className });
    const block = el("div", "box");
    const translated = el("div", "line");
    const source = el("div", "line");
    const t = el("span", "t");
    const o = el("span", "o");
    translated.append(t);
    source.append(o);
    block.append(translated, source);
    root.append(block);

    let style = settings;
    let onlyOriginal = false;
    let text = "";
    let translation = "";
    let box = "";
    let frame = 0;

    // Hiding and showing again puts it on top of whatever has just gone fullscreen.
    function show() {
      if (host.matches(":popover-open")) host.hidePopover();
      if (!host.isConnected) document.documentElement.append(host);
      host.showPopover();
      box = "";
    }

    function render() {
      const mode = onlyOriginal ? "original" : style.mode;
      const active = cues.active(video.currentTime * 1000).slice(-2);
      const original = mode === "translation" ? "" : active.map((c) => c.text).join("\n");
      const other = mode === "original" ? "" : active.map((c) => c.translation).filter((s) => typeof s === "string" && s).join("\n");
      if (original !== text) o.textContent = text = original;
      if (other !== translation) t.textContent = translation = other;
      const reserve = mode === "bilingual" && Boolean(text);
      translated.classList.toggle("reserve", reserve);
      if (!text && !translation) return;
      const r = video.getBoundingClientRect();
      const margin = Math.min(Math.max(r.height * 0.12, 40), 80) + (r.height * style.position) / 100;
      const size = Math.min(Math.max(Math.round(r.height * 0.05 * SCALE[style.size]), 12), 64);
      const key = [r.left + r.width * 0.1, r.bottom - margin, r.width * 0.8, size, mode].join();
      if (key === box) return;
      box = key;
      host.style.setProperty("left", r.left + r.width * 0.1 + "px", "important");
      host.style.setProperty("top", r.bottom - margin + "px", "important");
      host.style.setProperty("width", r.width * 0.8 + "px", "important");
      block.classList.toggle("flip", style.order === "original");
      block.style.setProperty("--shade", `rgba(0, 0, 0, ${1 - style.transparency / 100})`);
      translated.style.fontSize = size + "px";
      source.style.fontSize = (mode === "bilingual" ? Math.max(Math.round(size * 0.78), 11) : size) + "px";
    }

    function redraw() {
      box = "";
      render();
    }

    const options = { signal: abort.signal, passive: true };
    for (const type of ["timeupdate", "seeking", "seeked", "play", "pause", "loadedmetadata", "resize"]) {
      video.addEventListener(type, render, options);
    }
    addEventListener("resize", render, options);
    addEventListener("scroll", render, { ...options, capture: true });
    document.addEventListener("fullscreenchange", () => {
      show();
      render();
    }, options);
    const observer = new ResizeObserver(render);
    observer.observe(video);
    const tick = () => {
      render();
      frame = video.requestVideoFrameCallback(tick);
    };
    show();
    tick();

    return {
      // What is on screen now, for the end-to-end tests.
      get text() {
        return text;
      },
      get translation() {
        return translation;
      },
      update(from, to, list) {
        cues.replace(from, to, list);
        render();
      },
      restyle(next) {
        style = next;
        redraw();
      },
      plain(on) {
        onlyOriginal = on;
        redraw();
      },
      destroy() {
        abort.abort();
        observer.disconnect();
        video.cancelVideoFrameCallback(frame);
        host.remove();
        text = translation = "";
      },
    };
  };
})();
