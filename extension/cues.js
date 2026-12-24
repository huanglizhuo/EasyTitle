// Cue store: sorted by start time, replaced by range. Classic script, also imported by tests.
globalThis.EasyCues = () => {
  let list = [];
  let longest = 0;
  return {
    get all() {
      return list;
    },
    replace(from, to, cues) {
      const added = cues.filter((c) => c.endMs > c.startMs && typeof c.text === "string");
      list = list.filter((c) => c.startMs < from || c.startMs >= to).concat(added);
      list.sort((a, b) => a.startMs - b.startMs);
      longest = list.reduce((n, c) => Math.max(n, c.endMs - c.startMs), 0);
    },
    active(ms) {
      let low = 0;
      let high = list.length;
      while (low < high) {
        const mid = (low + high) >> 1;
        if (list[mid].startMs <= ms) low = mid + 1;
        else high = mid;
      }
      const found = [];
      for (let i = low - 1; i >= 0 && list[i].startMs > ms - longest; i--) {
        if (list[i].endMs > ms) found.unshift(list[i]);
      }
      return found;
    },
  };
};
