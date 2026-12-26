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

// Follow-live: the sound was taken as it played, so a cue arrives after its own time. When nothing is in
// sync, the newest one is shown instead: for its own length and at least 2 s, never 15 s after it ended.
globalThis.EasyFollow = () => {
  let latest = [];
  let seen = "";
  let until = 0;
  return {
    // `cues` is one message's worth, in order; `ms` is where the video is now.
    arrive(cues, ms) {
      // Two lines, as the overlay shows at most: a chunk is often more than one.
      const last = cues.slice(-2);
      // A translation arriving late for an older range must not bring that range back.
      if (!last.length || last.at(-1).endMs < latest.at(-1)?.endMs) return;
      const key = JSON.stringify(last);
      if (key === seen) return;
      [latest, seen] = [last, key];
      until = ms + Math.max(2000, last.at(-1).endMs - last[0].startMs);
    },
    active(ms) {
      const shown = ms < until && latest[0]?.startMs <= ms && ms - latest.at(-1).endMs <= 15000;
      return shown ? latest : [];
    },
  };
};
