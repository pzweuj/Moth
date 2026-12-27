export const READER_BUFFER_BYTES = 32 * 1024 * 1024;

type Section = {
  load: (options?: { speculative?: boolean; signal?: AbortSignal }) => Promise<string | null>;
  unload: () => void;
  linear?: string;
  size?: number;
};

type SectionCacheOptions = {
  ahead?: number;
  getResourceBytes?: () => number;
  resourceBudget?: number;
};

/** Keep a small window of TXT or EPUB sections, including rewritten image URLs.
 * Serialize extraction because Foliate's shared resource reference counts are
 * not safe for concurrent section loads. Foreground loads reuse pending work.
 */
export function cacheSections(sections: Section[], fixedLayout = false, options: SectionCacheOptions = {}) {
  const originals = sections.map((section) => ({
    load: section.load.bind(section),
    unload: section.unload.bind(section),
  }));
  const entries = new Map<number, { promise: Promise<string | null>; loaded: boolean }>();
  let retained = new Set<number>();
  let queue: Promise<unknown> = Promise.resolve();
  let closed = false;
  let current = -1;
  const ahead = options.ahead ?? 3;
  const behind = fixedLayout ? 2 : 1;
  let generation = 0;
  let preparing: { index: number; controller: AbortController; foreground: boolean } | null = null;

  const release = (index: number) => {
    if (!entries.get(index)?.loaded) return;
    entries.delete(index);
    originals[index].unload();
  };
  const load = (index: number, speculative = false): Promise<string | null> => {
    const cached = entries.get(index);
    if (cached) {
      // A tap on a prefetched section is foreground work. If the speculative
      // request is rejected by the resource budget, retry it without that
      // restriction instead of surfacing a prefetch-only failure.
      return speculative ? cached.promise : cached.promise.catch(() => load(index, false));
    }
    const entry = { promise: Promise.resolve<string | null>(null), loaded: false };
    entry.promise = queue.then(async () => {
      if (closed || !retained.has(index)) {
        entries.delete(index);
        return null;
      }
      try {
        if (speculative) preparing = { index, controller: new AbortController(), foreground: false };
        const src = await originals[index].load(preparing ? { speculative: true, signal: preparing.controller.signal } : undefined);
        if (speculative && options.getResourceBytes && options.resourceBudget && options.getResourceBytes() > options.resourceBudget) {
          throw new Error("章节超出预加载容量");
        }
        entry.loaded = true;
        if (closed || !retained.has(index)) release(index);
        return src;
      } catch (error) {
        entries.delete(index);
        // Failed transforms can still own some successfully loaded resources.
        originals[index].unload();
        throw error;
      } finally {
        preparing = null;
      }
    });
    entries.set(index, entry);
    queue = entry.promise.catch(() => undefined);
    return entry.promise;
  };

  const evictForPrefetch = (index: number) => {
    const getResourceBytes = options.getResourceBytes;
    const resourceBudget = typeof options.resourceBudget === "number" ? options.resourceBudget : NaN;
    if (!getResourceBytes || !Number.isFinite(resourceBudget) || resourceBudget <= 0) return true;
    const expected = Math.max(0, sections[index].size ?? 0);
    if (getResourceBytes() + expected <= resourceBudget) return true;
    const protectedIndexes = new Set([current]);
    if (fixedLayout) {
      protectedIndexes.add(current - 1);
      protectedIndexes.add(current + 1);
    }
    const candidates = Array.from(entries.keys())
      .filter((candidate) => entries.get(candidate)?.loaded && !protectedIndexes.has(candidate)
        && (candidate < current || candidate > index))
      .sort((left, right) => Math.abs(right - current) - Math.abs(left - current));
    for (const candidate of candidates) {
      release(candidate);
      if (getResourceBytes() + expected <= resourceBudget) break;
    }
    return getResourceBytes() + expected <= resourceBudget;
  };

  // Schedule only one speculative extraction at a time. A jump can then
  // interrupt it without waiting behind the entire look-ahead window.
  const prefetch = async () => {
    const run = ++generation;
    if (closed || current < 0 || !navigator.onLine) return;
    for (let next = current + 1; next <= current + ahead && next < sections.length; next++) {
      if (run !== generation) return;
      if (sections[next].linear === "no" || entries.get(next)?.loaded) continue;
      if (!evictForPrefetch(next)) return;
      try {
        await load(next, true);
      } catch {
        return;
      }
    }
  };
  const pause = () => {
    generation++;
    if (!preparing?.foreground) preparing?.controller.abort();
  };
  window.addEventListener("offline", pause);
  window.addEventListener("online", prefetch);

  sections.forEach((section, index) => {
    section.load = (options) => {
      if (!options?.speculative && !entries.get(index)?.loaded) {
        if (preparing?.index === index) preparing.foreground = true;
        else pause();
      }
      retained.add(index);
      return load(index, options?.speculative === true);
    };
    // Evict only after relocation, when the old document is no longer visible.
    section.unload = () => {};
  });

  return {
    get signal() { return preparing?.controller.signal; },
    relocate(index: number) {
      if (closed || index === current || !Number.isInteger(index) || !sections[index]) return;
      current = index;
      retained = new Set(Array.from({ length: behind + ahead + 1 }, (_, i) => index - behind + i)
        .filter((i) => i >= 0 && i < sections.length));
      if (preparing && !retained.has(preparing.index)) pause();
      for (const previous of entries.keys()) if (!retained.has(previous)) release(previous);
      void prefetch();
    },
    async destroy() {
      closed = true;
      window.removeEventListener("offline", pause);
      window.removeEventListener("online", prefetch);
      generation++;
      preparing?.controller.abort();
      retained.clear();
      await queue;
      for (const index of entries.keys()) release(index);
      sections.forEach((section, index) => Object.assign(section, originals[index]));
    },
  };
}
