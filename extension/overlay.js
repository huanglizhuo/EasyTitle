// Draws cues over one video, says why there are none, and puts the EasyTitle button into the player's
// controls bar. It never talks to the worker: clicks go to `onPress`. destroy() leaves the page as it was.
(() => {
  // The translation slot has a fixed height (two lines), so its arrival moves nothing.
  const CSS = `
    .box { display: flex; flex-direction: column; align-items: center; }
    .box.flip { flex-direction: column-reverse; }
    .line { display: flex; flex-direction: column; justify-content: flex-end; align-items: center; max-width: 100%; }
    .flip .line { justify-content: flex-start; }
    .line.reserve { height: 2.8em; }
    .box span { display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: 2; overflow: hidden;
      white-space: pre-line; text-align: center; line-height: 1.35; padding: 0.05em 0.4em; border-radius: 0.2em;
      font-family: system-ui, sans-serif; color: #fff; background: var(--shade); text-shadow: 0 0 2px #000, 0 0 3px #000; }
    .box span:empty { display: none; }
    .grip { display: none; position: absolute; left: 50%; bottom: 100%; transform: translateX(-50%); width: 44px; height: 18px;
      margin: 0 0 3px; padding: 0; border: 1px solid rgba(255, 255, 255, 0.5); border-radius: 9px; background: rgba(0, 0, 0, 0.65);
      cursor: ns-resize; pointer-events: auto; touch-action: none; }
    .grip.show { display: block; }
    .grip::before { content: ""; position: absolute; left: 13px; top: 5px; width: 16px; height: 2px;
      border-top: 2px solid #fff; border-bottom: 2px solid #fff; }`;
  const TOGGLE_CSS = `
    button { position: relative; display: flex; align-items: center; justify-content: center; width: 32px; height: 32px;
      margin: 0; padding: 0; border: 0; border-radius: 8px; background: transparent; cursor: pointer; box-sizing: border-box; }
    button:hover { background: rgba(255, 255, 255, 0.2); }
    button:focus-visible { outline: 2px solid #2dd4bf; outline-offset: -2px; }
    img { width: 24px; height: 24px; display: block; border-radius: 5px; pointer-events: none; }
    button::after { content: ""; position: absolute; left: 50%; top: 50%; width: 26px; height: 2.5px; border-radius: 2px;
      background: #f87171; transform: translate(-50%, -50%) rotate(-45deg); opacity: 0; pointer-events: none; }
    button::after { display: none; }
    :is([data-state=off], [data-state=same], [data-state=unsupported], [data-state=drm], [data-state=tab], [data-state=invoke]) img { opacity: 0.45; filter: grayscale(1); }
    [data-state=off]::after { display: block; opacity: 1; }
    :is([data-state=behind], [data-state=engine], [data-state=host], [data-state=model])::after { display: block; opacity: 1;
      left: auto; right: 1px; top: 1px; width: 10px; height: 10px; transform: none; border: 1px solid #000; border-radius: 50%;
      background: #fbbf24; }
    :is([data-state=engine], [data-state=host], [data-state=model])::after { content: "!"; background: #dc2626; color: #fff;
      font: 700 9px/10px system-ui, sans-serif; text-align: center; }
    [data-state=preparing] img { width: 20px; height: 20px; }
    [data-state=preparing]::before { content: ""; position: absolute; inset: 1px; border-radius: 50%; pointer-events: none;
      border: 2px solid rgba(255, 255, 255, 0.35); border-top-color: #2dd4bf; animation: spin 1s linear infinite; }
    @keyframes spin { to { transform: rotate(1turn); } }
    @media (prefers-reduced-motion: reduce) { [data-state=preparing]::before { animation: none; border-color: #2dd4bf; } }`;
  const wrapRules = (extra) => [
    "display:inline-flex", "align-items:center", "justify-content:center", "flex:0 0 auto", "width:34px", "height:34px",
    "min-width:0", "max-width:none", "margin:0", "padding:0", "border:0", "box-sizing:border-box", "vertical-align:middle",
    "float:none", "line-height:0", "overflow:visible", "transform:none", "pointer-events:auto", "cursor:pointer", ...extra,
  ].map((rule) => rule + "!important").join(";");
  const WRAP_IN_BAR = wrapRules(["position:relative", "background:transparent", "border-radius:0"]);
  const WRAP_FALLBACK = wrapRules([
    "position:absolute", "background:rgba(18, 24, 23, 0.55)", "border-radius:9px", "box-shadow:0 1px 4px rgba(0,0,0,0.35)",
  ]);

  const SCALE = { small: 0.8, medium: 1, large: 1.3 };
  // Every state of the button has its own words: colour is never the only difference.
  const LABELS = {
    preparing: "正在准备字幕",
    on: "关闭此视频的字幕",
    behind: "字幕暂时落后",
    off: "开启此视频的字幕",
    same: "视频语言与字幕语言相同，点击仍然显示",
    engine: "字幕生成出错，点击重试",
    host: "未连接 EasyTitle，点击重试",
    model: "需要下载模型，点击查看",
    unsupported: "无法读取这个视频的声音",
    tab: "点击改用标签页声音",
    invoke: "请先点击工具栏的 EasyTitle 图标，再点这里改用标签页声音",
    drm: "该视频受版权保护，无法生成字幕",
  };
  // These are also said where the subtitles would be, for a few seconds.
  const FLASH = ["same", "engine", "host", "model", "unsupported", "drm", "tab", "invoke"];
  const PREPARING = "正在准备字幕…";
  const FOLLOWING = "跟播模式，字幕会晚几秒";
  // Known control-bar groups (right side or bottom bar) on common players.
  const KNOWN_BARS = [
    ".ytp-right-controls",
    ".bpx-player-ctrl-bottom-right",
    ".bpx-player-ctrl-bottom-center",
    ".art-control-right",
    ".art-controls-right",
    ".controls-right",
    ".control-bar-right",
  ];
  const NO_PARENT_TAGS = new Set(["VIDEO", "AUDIO", "IMG", "CANVAS", "IFRAME", "EMBED", "OBJECT"]);

  function parentAcrossShadow(node) {
    if (node.parentElement) return node.parentElement;
    const root = node.getRootNode?.();
    return root && root.host instanceof HTMLElement ? root.host : null;
  }

  function deepAll(root, selector, budget, out = []) {
    if (budget.n <= 0) return out;
    for (const node of root.querySelectorAll(selector)) {
      if (budget.n-- <= 0) return out;
      out.push(node);
    }
    if (typeof chrome !== "undefined" && chrome.dom?.openOrClosedShadowRoot) {
      for (const el of root.querySelectorAll("*")) {
        if (budget.n <= 0) break;
        if (!(el instanceof HTMLElement)) continue;
        const shadow = chrome.dom.openOrClosedShadowRoot(el);
        if (shadow) deepAll(shadow, selector, budget, out);
      }
    }
    return out;
  }

  // A bottom control strip overlapping the lower part of the video (and not a top bar or whole player).
  function fitsBar(bar, vr) {
    const r = bar.getBoundingClientRect();
    if (r.width < 60 || r.width > vr.width + 24 || r.height < 24 || r.height > 90) return false;
    if (r.top < vr.top + vr.height * 0.5 || r.bottom > vr.bottom + 48 || r.top > r.bottom) return false;
    if (r.right <= vr.left || r.left >= vr.right) return false;
    const cs = getComputedStyle(bar);
    return cs.display !== "none" && cs.visibility !== "hidden";
  }

  function findControlsBar(video, selfWrap) {
    const vr = video.getBoundingClientRect();
    const scopes = [];
    let node = video;
    while (node && scopes.length < 7) {
      node = parentAcrossShadow(node);
      if (!node || node === document.body || node === document.documentElement) break;
      scopes.push(node);
    }
    const usable = (el) => el && el !== selfWrap && !selfWrap.contains(el) && fitsBar(el, vr);

    for (const selector of KNOWN_BARS) {
      for (const scope of scopes) {
        const list = deepAll(scope, selector, { n: 400 });
        for (const el of list) if (usable(el)) return el;
      }
    }

    for (const scope of scopes) {
      const candidates = deepAll(scope, "div, ul, nav", { n: 600 }).filter((el) => {
        if (!usable(el)) return false;
        const cls = typeof el.className === "string" ? el.className : "";
        return /control|ctrl/i.test(cls);
      });
      let best = null;
      let bestScore = -1;
      for (const el of candidates) {
        const cls = el.className;
        let score = 0;
        if (/right/i.test(cls)) score += 4;
        if (/bar/i.test(cls)) score += 2;
        if (el.children.length >= 2) score += 2;
        if (score > bestScore) {
          bestScore = score;
          best = el;
        }
      }
      if (best) return best;
    }
    return null;
  }

  globalThis.EasyOverlay = (video, settings, onPress) => {
    const cues = EasyCues();
    let live = null; // follow-live mode, once the sound is being recorded as it plays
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

    // Its own closed shadow root so the button keeps its style both inside page controls and inside the popover.
    const wrap = el("span", "");
    wrap.setAttribute("data-easytitle-toggle", "");
    const wrapRoot = wrap.attachShadow({ mode: "closed" });
    const toggleSheet = new CSSStyleSheet();
    toggleSheet.replaceSync(TOGGLE_CSS);
    wrapRoot.adoptedStyleSheets = [toggleSheet];
    const toggle = el("button", "");
    toggle.type = "button";
    const icon = el("img", "");
    icon.src = chrome.runtime.getURL("icons/icon-128.png");
    icon.alt = "";
    toggle.append(icon);
    wrapRoot.append(toggle);

    const translated = el("div", "line");
    const source = el("div", "line");
    const t = el("span", "t");
    const o = el("span", "o");
    translated.append(t);
    source.append(o);
    const notice = el("div", "line");
    notice.setAttribute("role", "status");
    const n = el("span", "n");
    notice.append(n);
    block.append(translated, source, notice);
    // Pointer only; the keyboard way is the position slider in the panel.
    const grip = el("button", "grip");
    grip.type = "button";
    grip.tabIndex = -1;
    grip.title = "拖动调整字幕位置";
    grip.setAttribute("aria-label", grip.title);
    root.append(block, grip);

    let style = settings;
    let current = "";
    let tip = "";
    let tipTimer = 0;
    let announced = false;
    let drag = null; // {y, from} while the grip is held
    let onlyOriginal = false;
    let text = "";
    let translation = "";
    let box = "";
    let frame = 0;
    let bar = null;
    let lastFind = -Infinity;
    let lastVerify = -Infinity;
    let modeInBar = null;
    let fallbackBox = "";

    // Hiding and showing again puts it on top of whatever has just gone fullscreen.
    function mountParent() {
      const fs = document.fullscreenElement;
      // A container fullscreen element is a real DOM parent; native video/img/canvas fullscreen is not.
      if (fs instanceof HTMLElement && !NO_PARENT_TAGS.has(fs.tagName)) return fs;
      return document.documentElement;
    }

    function show() {
      const parent = mountParent();
      if (host.matches(":popover-open")) host.hidePopover();
      if (host.parentNode !== parent) {
        host.remove();
        parent.append(host);
      } else if (!host.isConnected) {
        parent.append(host);
      }
      host.showPopover();
      box = "";
    }

    function syncToggle(force = false) {
      if (!style.inVideoToggle) {
        if (wrap.isConnected) wrap.remove();
        bar = null;
        return;
      }
      const now = performance.now();
      if (bar && (force || now - lastVerify > 1000)) {
        lastVerify = now;
        if (!bar.isConnected || !fitsBar(bar, video.getBoundingClientRect())) bar = null;
      }
      if (!bar && (force || now - lastFind > 500)) {
        lastFind = now;
        bar = findControlsBar(video, wrap);
      }
      if (bar && bar.isConnected) {
        if (modeInBar !== true) {
          wrap.style.cssText = WRAP_IN_BAR;
          modeInBar = true;
        }
        if (wrap.parentNode !== bar) bar.prepend(wrap);
        return;
      }
      if (modeInBar !== false) {
        wrap.style.cssText = WRAP_FALLBACK;
        modeInBar = false;
        fallbackBox = "";
      }
      // No DOM control bar found (e.g. native-only controls): sit low at the bottom-left, never top-right.
      const r = video.getBoundingClientRect();
      const hr = host.getBoundingClientRect();
      const key = [r.left, r.bottom, hr.left, hr.top].join();
      if (key !== fallbackBox) {
        fallbackBox = key;
        wrap.style.setProperty("left", r.left + 12 - hr.left + "px", "important");
        wrap.style.setProperty("top", r.bottom - 52 - hr.top + "px", "important");
      }
      if (wrap.parentNode !== root) root.append(wrap);
    }

    function say(text, ms) {
      clearTimeout(tipTimer);
      tip = text;
      if (ms) tipTimer = setTimeout(() => say(""), ms);
      redraw();
    }

    function label() {
      if (!LABELS[current]) return;
      const words = live && ["preparing", "on"].includes(current) ? `${LABELS[current]}（${FOLLOWING}）` : LABELS[current];
      toggle.title = wrap.title = words;
      toggle.setAttribute("aria-label", words);
    }

    function state(name) {
      if (name === current) return;
      current = name;
      toggle.dataset.state = name;
      label();
      // Once per session: after a seek the spinning button is enough.
      if (name === "preparing" && !announced) say(PREPARING);
      else if (FLASH.includes(name)) say(LABELS[name], 4000);
      else say("");
      announced ||= name === "preparing";
    }

    for (const type of ["pointerdown", "mousedown", "mouseup", "dblclick"]) {
      toggle.addEventListener(type, (event) => event.stopPropagation(), { signal: abort.signal });
    }
    toggle.addEventListener("click", (event) => {
      event.stopPropagation();
      if (!event.isTrusted) return;
      // Said again: on an older Chrome the panel may not open.
      if (FLASH.includes(current) && current !== "same") say(LABELS[current], 4000);
      onPress(current);
    }, { signal: abort.signal });

    // The grip keeps its pointer to itself; the rest of the subtitles lets everything through to the player.
    for (const type of ["mousedown", "mouseup", "click", "dblclick", "touchstart", "touchend"]) {
      grip.addEventListener(type, (event) => event.stopPropagation(), { signal: abort.signal });
    }
    const onGrip = (type, handle) => grip.addEventListener(type, (event) => {
      event.stopPropagation();
      handle(event);
    }, { signal: abort.signal });
    onGrip("pointerdown", (event) => {
      if (!event.isTrusted || event.button !== 0) return;
      event.preventDefault();
      grip.setPointerCapture(event.pointerId);
      drag = { y: event.clientY, from: style.position };
    });
    onGrip("pointermove", (event) => {
      if (!drag) return;
      const height = video.getBoundingClientRect().height || 1;
      const position = Math.min(70, Math.max(0, Math.round(drag.from + ((drag.y - event.clientY) / height) * 100)));
      style = { ...style, position };
      redraw();
    });
    onGrip("pointerup", () => {
      if (!drag) return;
      drag = null;
      const { position } = style;
      // Read first: everything else in the settings belongs to whoever wrote it last.
      chrome.storage.local.get("settings").then(({ settings }) => chrome.storage.local.set({ settings: { ...settings, position } }));
    });
    onGrip("pointercancel", () => {
      if (!drag) return;
      style = { ...style, position: drag.from };
      drag = null;
      redraw();
    });
    document.addEventListener("pointermove", (event) => {
      if (drag) return;
      const r = host.getBoundingClientRect();
      // 24 px above the text is where the grip itself sits.
      const near = Boolean(text || translation) && event.clientX >= r.left && event.clientX <= r.right &&
        event.clientY >= r.top - 24 && event.clientY <= r.bottom;
      grip.classList.toggle("show", near);
    }, { signal: abort.signal, passive: true, capture: true });

    function render() {
      const mode = onlyOriginal ? "original" : style.mode;
      const at = video.currentTime * 1000;
      const synced = cues.active(at).slice(-2);
      const active = synced.length || !live ? synced : live.active(at);
      const original = mode === "translation" ? "" : active.map((c) => c.text).join("\n");
      const other = mode === "original" ? "" : active.map((c) => c.translation).filter((s) => typeof s === "string" && s).join("\n");
      if (original !== text) o.textContent = text = original;
      if (other !== translation) t.textContent = translation = other;
      const reserve = mode === "bilingual" && Boolean(text);
      translated.classList.toggle("reserve", reserve);
      // The notice makes way for subtitles.
      const shown = text || translation ? "" : tip;
      if (n.textContent !== shown) n.textContent = shown;
      if (!text && !translation && !drag) grip.classList.remove("show");
      if (text || translation || shown || drag) {
        const r = video.getBoundingClientRect();
        const margin = Math.min(Math.max(r.height * 0.12, 40), 80) + (r.height * style.position) / 100;
        const size = Math.min(Math.max(Math.round(r.height * 0.05 * SCALE[style.size]), 12), 64);
        const key = [r.left + r.width * 0.1, r.bottom - margin, r.width * 0.8, size, mode].join();
        if (key !== box) {
          box = key;
          host.style.setProperty("left", r.left + r.width * 0.1 + "px", "important");
          host.style.setProperty("top", r.bottom - margin + "px", "important");
          host.style.setProperty("width", r.width * 0.8 + "px", "important");
          block.classList.toggle("flip", style.order === "original");
          block.style.setProperty("--shade", `rgba(0, 0, 0, ${1 - style.transparency / 100})`);
          translated.style.fontSize = size + "px";
          source.style.fontSize = (mode === "bilingual" ? Math.max(Math.round(size * 0.78), 11) : size) + "px";
          notice.style.fontSize = source.style.fontSize;
        }
      }
      // After the text: the fallback button is placed relative to the box it just changed.
      syncToggle(false);
    }

    function redraw() {
      box = "";
      render();
    }

    const options = { signal: abort.signal, passive: true };
    for (const type of ["timeupdate", "seeking", "seeked", "play", "pause", "loadedmetadata", "resize"]) {
      video.addEventListener(type, render, options);
    }
    addEventListener("resize", () => {
      lastVerify = -Infinity;
      render();
    }, options);
    addEventListener("scroll", render, { ...options, capture: true });
    document.addEventListener("fullscreenchange", () => {
      show();
      syncToggle(true);
      render();
    }, options);
    const observer = new ResizeObserver(render);
    observer.observe(video);
    const tick = () => {
      render();
      frame = video.requestVideoFrameCallback(tick);
    };
    show();
    syncToggle(true);
    tick();
    const toggleTimer = setInterval(() => syncToggle(false), 1000);

    return {
      // What is on screen now, for the end-to-end tests.
      get text() {
        return text;
      },
      get translation() {
        return translation;
      },
      state,
      // Follow-live from here on; called again at every new recording, which forgets the last cue shown.
      follow() {
        live = EasyFollow();
        label();
      },
      // A line said over the video until it is cleared; clearing leaves any other line alone.
      notice(line, only) {
        if (only === undefined ? tip !== line : tip === only) say(line);
      },
      update(from, to, list) {
        cues.replace(from, to, list);
        live?.arrive(list, video.currentTime * 1000);
        if (tip === PREPARING && list.length) say("");
        render();
      },
      clear() {
        cues.replace(-Infinity, Infinity, []);
        render();
      },
      restyle(next) {
        const toggleChanged = style.inVideoToggle !== next.inVideoToggle;
        style = next;
        if (toggleChanged) syncToggle(true);
        redraw();
      },
      plain(on) {
        onlyOriginal = on;
        redraw();
      },
      destroy() {
        abort.abort();
        clearInterval(toggleTimer);
        clearTimeout(tipTimer);
        observer.disconnect();
        video.cancelVideoFrameCallback(frame);
        wrap.remove();
        host.remove();
        text = translation = box = fallbackBox = "";
        bar = null;
      },
    };
  };
})();
