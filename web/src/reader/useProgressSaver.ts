import { useCallback, useEffect, useRef, useState } from "react";
import { api, type ProgressWrite, type ReadingPosition } from "../api";

type PendingWrite = {
  publicationId: number;
  value: ProgressWrite;
  request?: Promise<void>;
  confirmed?: boolean;
};

type Options = {
  publicationId: number;
  contentVersion: string;
};

type ProgressSaver = {
  save: (position: ReadingPosition, contentVersion?: string) => void;
  flush: () => Promise<void>;
  retry: () => Promise<void>;
  error: string;
  offline: boolean;
};

const DEBOUNCE_MS = 450;
const SAVE_ERROR = "进度保存失败，请检查服务器连接";

function newWriterId(): string {
  // getRandomValues also works when a local installation is served over HTTP.
  return Array.from(crypto.getRandomValues(new Uint8Array(16)), byte => byte.toString(16).padStart(2, "0")).join("");
}

export function useProgressSaver({ publicationId, contentVersion }: Options): ProgressSaver {
  const timer = useRef<number | null>(null);
  const queue = useRef(Promise.resolve());
  const writer = useRef<{ publicationId: number; id: string; sequence: number } | null>(null);
  const latest = useRef<PendingWrite | null>(null);
  const mounted = useRef(false);
  const [error, setError] = useState("");
  const [offline, setOffline] = useState(() => !navigator.onLine);
  const disconnected = useRef(offline);
  const retryDelay = useRef(2000);

  const send = useCallback((pending: PendingWrite): Promise<void> => {
    if (pending.confirmed) return Promise.resolve();
    if (pending.request) return pending.request;
    // Any request still in flight when the browser exits must be able to
    // finish. The server orders requests by writer and sequence.
    pending.request = api.saveProgress(pending.publicationId, pending.value, { keepalive: true })
      .then(() => {
        pending.confirmed = true;
        if (mounted.current && latest.current === pending) {
          retryDelay.current = 2000;
          setError("");
        }
      })
      .catch(reason => {
        if (mounted.current && latest.current === pending) {
          setError(SAVE_ERROR);
          // A server outage or Wi-Fi handoff may never emit an online event.
          if (!disconnected.current && (!reason?.status || reason.status >= 500)) {
            timer.current = window.setTimeout(() => {
              timer.current = null;
              if (latest.current === pending && !disconnected.current) void send(pending).catch(() => undefined);
            }, retryDelay.current);
            retryDelay.current = Math.min(30000, retryDelay.current * 2);
          }
        }
        throw reason;
      })
      .finally(() => { pending.request = undefined; });
    return pending.request;
  }, []);

  const flush = useCallback((): Promise<void> => {
    if (timer.current !== null) {
      window.clearTimeout(timer.current);
      timer.current = null;
    }
    return latest.current ? send(latest.current) : Promise.resolve();
  }, [send]);

  const save = useCallback((position: ReadingPosition, version = contentVersion): void => {
    if (!Number.isFinite(publicationId) || publicationId <= 0 || !version) return;
    if (writer.current?.publicationId !== publicationId) {
      writer.current = { publicationId, id: newWriterId(), sequence: 0 };
    }
    const pending: PendingWrite = {
      publicationId,
      value: {
        content_version: version,
        position,
        writer_id: writer.current.id,
        sequence: ++writer.current.sequence,
      },
    };
    latest.current = pending;
    setError("");
    if (timer.current !== null) window.clearTimeout(timer.current);
    if (disconnected.current) return;
    timer.current = window.setTimeout(() => {
      timer.current = null;
      queue.current = queue.current.then(() => {
        if (latest.current === pending && !disconnected.current) return send(pending);
      }).catch(() => undefined);
    }, DEBOUNCE_MS);
  }, [contentVersion, publicationId, send]);

  const retry = useCallback((): Promise<void> => {
    setError("");
    return flush().catch(() => undefined);
  }, [flush]);

  useEffect(() => {
    mounted.current = true;
    setError("");
    const onOffline = () => {
      disconnected.current = true;
      setOffline(true);
    };
    const onOnline = () => {
      disconnected.current = false;
      setOffline(false);
      retryDelay.current = 2000;
      void flush().catch(() => undefined);
    };
    const onPageHide = () => { void flush().catch(() => undefined); };
    const onVisibilityChange = () => {
      if (document.visibilityState === "hidden") onPageHide();
    };
    document.addEventListener("visibilitychange", onVisibilityChange);
    window.addEventListener("pagehide", onPageHide);
    window.addEventListener("offline", onOffline);
    window.addEventListener("online", onOnline);
    return () => {
      window.removeEventListener("offline", onOffline);
      window.removeEventListener("online", onOnline);
      document.removeEventListener("visibilitychange", onVisibilityChange);
      window.removeEventListener("pagehide", onPageHide);
      mounted.current = false;
      onPageHide();
      latest.current = null;
    };
  }, [flush, publicationId]);

  return { save, flush, retry, error, offline };
}
