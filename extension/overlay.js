// Draws cues over one video. destroy() leaves the page as it was.
(() => {
  const CSS = `
    div { display: flex; justify-content: center; }
    span { display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: 2; overflow: hidden;
      white-space: pre-line; text-align: center; line-height: 1.35; padding: 0.05em 0.4em; border-radius: 0.2em;
      font-family: system-ui, sans-serif; color: #fff; background: rgba(0, 0, 0, 0.72); text-shadow: 0 0 2px #000; }
    span:empty { display: none; }`;

  globalThis.EasyOverlay = (video) => {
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
    const line = document.createElement("div");
    const span = document.createElement("span");
    line.append(span);
    root.append(line);

    let text = "";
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
      const next = cues.active(video.currentTime * 1000).slice(-2).map((c) => c.text).join("\n");
      if (next !== text) span.textContent = text = next;
      if (!text) return;
      const r = video.getBoundingClientRect();
      const margin = Math.min(Math.max(r.height * 0.12, 40), 80);
      const size = Math.min(Math.max(Math.round(r.height * 0.05), 12), 48);
      const key = [r.left + r.width * 0.1, r.bottom - margin, r.width * 0.8, size].join();
      if (key === box) return;
      box = key;
      const [left, top, width] = key.split(",");
      host.style.setProperty("left", left + "px", "important");
      host.style.setProperty("top", top + "px", "important");
      host.style.setProperty("width", width + "px", "important");
      span.style.fontSize = size + "px";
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
      get text() {
        return text;
      },
      update(from, to, list) {
        cues.replace(from, to, list);
        render();
      },
      destroy() {
        abort.abort();
        observer.disconnect();
        video.cancelVideoFrameCallback(frame);
        host.remove();
        text = "";
      },
    };
  };
})();
