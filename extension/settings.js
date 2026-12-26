// Settings and the two language lists (mirrors of tr_core SOURCES/TARGETS). Classic script.
globalThis.EasySettings = (() => {
  const SOURCES = [
    ["auto", "自动检测"], ["en", "英语"], ["zh", "中文"], ["ja", "日语"], ["ko", "韩语"], ["fr", "法语"], ["de", "德语"],
    ["es", "西班牙语"], ["it", "意大利语"], ["pt", "葡萄牙语"], ["ar", "阿拉伯语"], ["el", "希腊语"], ["nl", "荷兰语"],
    ["pl", "波兰语"], ["vi", "越南语"],
  ];
  const TARGETS = [
    ["zh", "简体中文"], ["en", "英语"], ["ja", "日语"], ["ko", "韩语"], ["fr", "法语"], ["de", "德语"], ["es", "西班牙语"],
    ["it", "意大利语"], ["pt", "葡萄牙语"], ["ar", "阿拉伯语"], ["ru", "俄语"], ["vi", "越南语"], ["th", "泰语"],
    ["nl", "荷兰语"], ["pl", "波兰语"], ["el", "希腊语"],
  ];
  // key: [default, allowed values or [min, max]]
  const FIELDS = {
    enabled: [true, [true, false]], // the popup's main button, not in the form
    source: ["auto", SOURCES.map(([code]) => code)],
    target: ["zh", TARGETS.map(([code]) => code)],
    mode: ["bilingual", ["bilingual", "translation", "original"]],
    asr: ["2b", ["2b", "nano"]],
    size: ["medium", ["small", "medium", "large"]],
    order: ["translation", ["translation", "original"]], // which one is on top
    transparency: [30, { min: 0, max: 100 }],
    position: [0, { min: 0, max: 70 }], // percent of the video height above the default place
  };
  // Anything stored can be stale or wrong; every field falls back on its own.
  function valid(stored) {
    return Object.fromEntries(
      Object.entries(FIELDS).map(([key, [fallback, allowed]]) => {
        const value = stored?.[key];
        const ok = Array.isArray(allowed)
          ? allowed.includes(value)
          : Number.isFinite(value) && value >= allowed.min && value <= allowed.max;
        return [key, ok ? value : fallback];
      }),
    );
  }
  return { SOURCES, TARGETS, valid };
})();
