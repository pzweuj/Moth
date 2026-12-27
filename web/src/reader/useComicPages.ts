import { useLayoutEffect, useMemo, useState } from "react";
import { fetchWithTimeout } from "../api";
import { READER_BUFFER_BYTES } from "./sectionCache";

type Page = { url: string; bytes: number };
type Snapshot = { urls: Map<number, string>; failed: Set<number> };
const AHEAD = 8;
const BEHIND = 2;

// Keep encoded images, never a queue of decoded Image elements. Only the
// foreground pages are published to React for display.
function comicBuffer(id: number, count: number, publish: (value: Snapshot) => void) {
  const pages = new Map<number, Page>();
  const requests = new Map<number, AbortController>();
  const failed = new Set<number>();
  let visible = new Set<number>();
  let bytes = 0;
  let start = 0;
  let end = -1;
  let stopped = false;

  function update() {
    const urls = new Map<number, string>();
    for (const index of visible) {
      const page = pages.get(index);
      if (page) urls.set(index, page.url);
    }
    publish({ urls, failed: new Set(failed) });
  }

  function release(index: number) {
    const page = pages.get(index);
    if (page) {
      URL.revokeObjectURL(page.url);
      bytes -= page.bytes;
      pages.delete(index);
    }
    requests.get(index)?.abort();
    requests.delete(index);
    failed.delete(index);
  }

  function pump() {
    if (!visible.size) return;
    for (const index of visible) {
      if (!pages.has(index) && !requests.has(index) && !failed.has(index)) void load(index);
    }
    if (stopped || requests.size || failed.size || !navigator.onLine || bytes >= READER_BUFFER_BYTES) return;
    for (let index = end + 1; index <= end + AHEAD && index < count; index++) {
      if (!pages.has(index)) {
        void load(index);
        return;
      }
    }
  }

  async function load(index: number) {
    const controller = new AbortController();
    requests.set(index, controller);
    try {
      const response = await fetchWithTimeout(`/api/v1/publications/${id}/pages/${index}`, {
        signal: controller.signal, cache: "no-store",
      });
      if (!response.ok) throw new Error("漫画页加载失败");
      const blob = await response.blob();
      if (controller.signal.aborted) return;
      // When large pages fill the budget, favor the next turn over older
      // pages. A visible page is never rejected for exceeding the budget.
      for (let previous = start - BEHIND; previous < start && bytes + blob.size > READER_BUFFER_BYTES; previous++) {
        release(previous);
      }
      if (visible.has(index)) {
        for (let next = end + AHEAD; next > end && bytes + blob.size > READER_BUFFER_BYTES; next--) {
          release(next);
        }
      }
      if (!visible.has(index) && bytes + blob.size > READER_BUFFER_BYTES) {
        stopped = true;
        return;
      }
      pages.set(index, { url: URL.createObjectURL(blob), bytes: blob.size });
      bytes += blob.size;
    } catch {
      if (controller.signal.aborted) return;
      if (visible.has(index)) failed.add(index);
      else stopped = true;
    } finally {
      if (requests.get(index) === controller) {
        requests.delete(index);
        if (visible.has(index)) update();
        pump();
      }
    }
  }

  function relocate(indices: number[]) {
    visible = new Set(indices);
    start = Math.min(...indices);
    end = Math.max(...indices);
    stopped = !indices.length;
    for (const index of pages.keys()) {
      if (index < start - BEHIND || index > end + AHEAD) release(index);
    }
    for (const index of requests.keys()) {
      if (index < start || index > end + AHEAD) release(index);
    }
    for (const index of failed) if (!visible.has(index)) failed.delete(index);
    update();
    pump();
  }

  return {
    relocate,
    fail(index: number) {
      if (!visible.has(index)) return;
      release(index);
      failed.add(index);
      update();
    },
    retry(index: number) {
      failed.delete(index);
      update();
      pump();
    },
    resume() {
      failed.clear();
      stopped = false;
      update();
      pump();
    },
    pause() {
      stopped = true;
      for (const index of requests.keys()) {
        if (!visible.has(index)) release(index);
      }
    },
    clear() {
      for (const index of requests.keys()) release(index);
      for (const index of pages.keys()) release(index);
      failed.clear();
      visible.clear();
    },
  };
}

export function useComicPages(id: number, count: number, visible: number[]) {
  const [snapshot, publish] = useState<Snapshot>(() => ({ urls: new Map(), failed: new Set() }));
  const buffer = useMemo(() => comicBuffer(id, count, publish), [id, count]);
  useLayoutEffect(() => {
    window.addEventListener("offline", buffer.pause);
    window.addEventListener("online", buffer.resume);
    return () => {
      window.removeEventListener("offline", buffer.pause);
      window.removeEventListener("online", buffer.resume);
      buffer.clear();
    };
  }, [buffer]);
  useLayoutEffect(() => buffer.relocate(visible), [buffer, visible]);
  return { ...snapshot, retry: buffer.retry, fail: buffer.fail };
}
