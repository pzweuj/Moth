import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useState, type ComponentProps } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ComicReader } from "./ComicReader";
import type { BookDetail } from "../api";

const detail = {
  id: 7,
  title: "测试漫画",
  author: null,
  source_format: "cbz",
  reader_format: "cbz",
  cover_url: undefined,
  progress: 0,
  content_version: "v1",
  file_size: 1,
  filename: "test.cbz",
  directory_path: "测试",
  parse_status: "ok",
  chapters: [],
  pages: [0, 1, 2].map((idx) => ({ idx, path: `${idx}.jpg`, mime: "image/jpeg", width: 100, height: 150 })),
} as BookDetail;

const settings = { mode: "single", direction: "ltr", fit: "screen" } as const;

function mockContentBounds() {
  const content = document.querySelector<HTMLDivElement>(".reader-content");
  if (!content) throw new Error("missing reader content");
  content.getBoundingClientRect = () => ({ left: 0, right: 1000, top: 0, bottom: 700, width: 1000, height: 700, x: 0, y: 0, toJSON: () => ({}) });
  return content;
}

const touch = (x: number, y = 200) => ({ identifier: 1, clientX: x, clientY: y });

describe("ComicReader page navigation", () => {
  beforeEach(() => {
    vi.stubGlobal("fetch", vi.fn(async (url: string) => ({
      ok: true, blob: async () => ({ url, size: 100 }),
    })));
    vi.stubGlobal("URL", class extends URL {
      static createObjectURL = vi.fn((blob: Blob) => "blob:" + (blob as Blob & { url: string }).url);
      static revokeObjectURL = vi.fn();
    });
  });
  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
  });

  it("keeps eight pages ahead, reuses two behind, and releases all URLs on close", async () => {
    const pages = Array.from({ length: 20 }, (_, idx) => ({ ...detail.pages[0], idx }));
    const view = render(<ComicReader detail={{ ...detail, pages }} settings={settings} navigationRequest={null}
      onProgress={vi.fn()} onCurrentPageChange={vi.fn()} />);
    await waitFor(() => expect(URL.createObjectURL).toHaveBeenCalledTimes(9));
    expect(fetch).toHaveBeenCalledTimes(9);
    for (let i = 1; i <= 3; i++) {
      fireEvent.click(screen.getByText("下一页"));
      await waitFor(() => expect(URL.createObjectURL).toHaveBeenCalledTimes(9 + i));
    }
    expect(URL.revokeObjectURL).toHaveBeenCalledTimes(1);
    expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:/api/v1/publications/7/pages/0");
    fireEvent.click(screen.getByText("上一页"));
    fireEvent.click(screen.getByText("上一页"));
    expect(screen.getByAltText("第 2 页")).toHaveAttribute("src", "blob:/api/v1/publications/7/pages/1");
    expect(fetch).toHaveBeenCalledTimes(12);
    view.unmount();
    expect(URL.revokeObjectURL).toHaveBeenCalledTimes(12);
  });

  it("stops speculative work at the byte budget but allows a large foreground page", async () => {
    vi.stubGlobal("fetch", vi.fn(async (url: string) => ({
      ok: true, blob: async () => ({ url, size: 33 * 1024 * 1024 }),
    })));
    render(<ComicReader detail={detail} settings={settings} navigationRequest={null}
      onProgress={vi.fn()} onCurrentPageChange={vi.fn()} />);
    await waitFor(() => expect(screen.getByAltText("第 1 页")).toHaveAttribute("src"));
    expect(fetch).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByText("下一页"));
    await waitFor(() => expect(screen.getByAltText("第 2 页")).toHaveAttribute("src"));
    expect(fetch).toHaveBeenCalledTimes(2);
    expect(URL.revokeObjectURL).toHaveBeenCalledTimes(1);
  });

  it("loads a newly selected page without remounting", async () => {
    render(
      <ComicReader
        detail={detail}
        progress={null}
        settings={settings}
        navigationRequest={null}
        onCurrentPageChange={vi.fn()}
        onProgress={vi.fn()}
      />,
    );

    await waitFor(() => expect(screen.getByAltText("第 1 页")).toHaveAttribute("src", "blob:/api/v1/publications/7/pages/0"));
    fireEvent.click(screen.getByRole("button", { name: "下一页" }));
    await waitFor(() => expect(screen.getByAltText("第 2 页")).toHaveAttribute("src", "blob:/api/v1/publications/7/pages/1"));
  });

  it("uses the outer left and right click zones for paginated CBZ pages", async () => {
    render(
      <ComicReader
        detail={detail}
        progress={null}
        settings={settings}
        navigationRequest={null}
        onCurrentPageChange={vi.fn()}
        onProgress={vi.fn()}
      />,
    );
    const stage = document.querySelector<HTMLDivElement>(".reader-content");
    expect(stage).toBeTruthy();
    stage!.getBoundingClientRect = () => ({ left: 0, right: 1000, top: 0, bottom: 700, width: 1000, height: 700, x: 0, y: 0, toJSON: () => ({}) });

    await waitFor(() => expect(screen.getByAltText("第 1 页")).toBeInTheDocument());
    fireEvent.click(stage!, { clientX: 900 });
    await waitFor(() => expect(screen.getByAltText("第 2 页")).toBeInTheDocument());
    fireEvent.click(stage!, { clientX: 100 });
    await waitFor(() => expect(screen.getByAltText("第 1 页")).toBeInTheDocument());
  });

  it("handles jumps, odd final spreads, mode changes, retry and restored progress", async () => {
    const onProgress = vi.fn();
    let props: ComponentProps<typeof ComicReader> = {
      detail, settings, navigationRequest: null, onCurrentPageChange: vi.fn(), onProgress,
      progress: { content_version: "v1", position: { type: "cbz", page_index: 1, page_progress: 0.4, progress: 1.4 / 3 } },
    };
    const { rerender } = render(<ComicReader {...props} />);
    expect(screen.getByAltText("第 2 页")).toBeInTheDocument();
    expect(onProgress).toHaveBeenLastCalledWith(expect.objectContaining({ page_index: 1, progress: 2 / 3 }));
    props = { ...props, settings: { ...settings, mode: "double" } };
    rerender(<ComicReader {...props} />);
    expect(screen.getByAltText("第 3 页")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "下一页" })).toBeDisabled();
    props = { ...props, navigationRequest: { id: "0", token: 1 } };
    rerender(<ComicReader {...props} />);
    fireEvent.click(screen.getByRole("button", { name: "下一页" }));
    expect(screen.getAllByRole("img")).toHaveLength(1);
    const last = screen.getByAltText("第 3 页");
    await waitFor(() => expect(last).toHaveAttribute("src"));
    fireEvent.error(last);
    fireEvent.click(screen.getByRole("button", { name: "重试" }), { clientX: 999 });
    await waitFor(() => expect(screen.getByAltText("第 3 页")).toHaveAttribute("src", "blob:/api/v1/publications/7/pages/2"));
    expect(onProgress).toHaveBeenLastCalledWith(expect.objectContaining({ page_index: 2 }));
    props = { ...props, settings };
    rerender(<ComicReader {...props} />);
    expect(screen.getByAltText("第 3 页")).toBeInTheDocument();
  });

  it("keeps a center tap after the toolbar rerenders and ignores the delayed click", async () => {
    function Host() {
      const [open, setOpen] = useState(false);
      return <>
        <div data-testid="toolbar">{open ? "shown" : "hidden"}</div>
        <ComicReader detail={detail} settings={settings} navigationRequest={null} onProgress={vi.fn()} onCurrentPageChange={vi.fn()} onCenterTap={() => setOpen((value) => !value)} onPageTurn={() => setOpen(false)} />
      </>;
    }
    render(<Host />);
    const content = mockContentBounds();
    const point = touch(500);
    fireEvent.touchStart(content, { touches: [point], changedTouches: [point] });
    fireEvent.touchEnd(content, { touches: [], changedTouches: [point] });
    fireEvent.click(content, { clientX: 500, clientY: 200 });
    expect(screen.getByTestId("toolbar")).toHaveTextContent("shown");
    await waitFor(() => expect(screen.getByAltText("第 1 页")).toHaveAttribute("src"));
  });

  it("turns one page when a touch rerenders the reader before its compatibility click", async () => {
    function Host() {
      const [, setTick] = useState(0);
      return <ComicReader detail={detail} settings={settings} navigationRequest={null} onProgress={vi.fn()} onCurrentPageChange={vi.fn()} onPageTurn={() => setTick((value) => value + 1)} />;
    }
    render(<Host />);
    const content = mockContentBounds();
    const point = touch(900);
    fireEvent.touchStart(content, { touches: [point], changedTouches: [point] });
    fireEvent.touchEnd(content, { touches: [], changedTouches: [point] });
    fireEvent.click(content, { clientX: 900, clientY: 200 });
    await waitFor(() => expect(screen.getByAltText("第 2 页")).toHaveAttribute("src"));
    expect(screen.queryByAltText("第 3 页")).not.toBeInTheDocument();
  });

  it("applies a later reading direction without reinstalling the gesture listener", async () => {
    const props = { detail, settings, navigationRequest: null, onProgress: vi.fn(), onCurrentPageChange: vi.fn() };
    const { rerender } = render(<ComicReader {...props} />);
    const content = mockContentBounds();
    rerender(<ComicReader {...props} settings={{ ...settings, direction: "rtl" }} />);
    fireEvent.click(content, { clientX: 100, clientY: 200 });
    await waitFor(() => expect(screen.getByAltText("第 2 页")).toHaveAttribute("src"));
  });

  it("turns one spread per RTL touch and ignores its synthetic click", async () => {
    render(<ComicReader detail={detail} settings={{ ...settings, direction: "rtl", mode: "double" }} navigationRequest={null} onProgress={vi.fn()} onCurrentPageChange={vi.fn()} />);
    const content = document.querySelector<HTMLDivElement>(".reader-content")!;
    content.getBoundingClientRect = () => ({ left: 0, right: 1000, top: 0, bottom: 700, width: 1000, height: 700 } as DOMRect);
    const touch = { identifier: 1, clientX: 100, clientY: 200 };
    fireEvent.touchStart(content, { touches: [touch], changedTouches: [touch] });
    fireEvent.touchEnd(content, { touches: [], changedTouches: [touch] });
    fireEvent.click(content, { clientX: 900, clientY: 200 });
    await waitFor(() => expect(screen.getByAltText("第 3 页")).toHaveAttribute("src"));
    expect(screen.queryByAltText("第 1 页")).not.toBeInTheDocument();
  });

  it("restores paginated scroll and saves the position before the page hides", async () => {
    const onProgress = vi.fn();
    const progress = { content_version: "v1", position: { type: "cbz" as const, page_index: 0, page_progress: 0.5, progress: 1 / 3 } };
    const { rerender } = render(<ComicReader detail={detail} progress={progress} settings={settings} navigationRequest={null} onProgress={onProgress} onCurrentPageChange={vi.fn()} />);
    const content = mockContentBounds();
    Object.defineProperty(content, "scrollHeight", { configurable: true, value: 1000 });
    Object.defineProperty(content, "clientHeight", { configurable: true, value: 400 });
    let scrollTop = 0;
    Object.defineProperty(content, "scrollTop", { configurable: true, get: () => scrollTop, set: (value: number) => { scrollTop = value; } });
    rerender(<ComicReader detail={detail} progress={progress} settings={{ ...settings, fit: "width" }} navigationRequest={null} onProgress={onProgress} onCurrentPageChange={vi.fn()} />);
    expect(scrollTop).toBe(300);
    scrollTop = 150;
    fireEvent.scroll(content);
    fireEvent(window, new Event("pagehide"));
    expect(onProgress).toHaveBeenLastCalledWith(expect.objectContaining({ page_index: 0, page_progress: 0.25 }));
    await waitFor(() => expect(screen.getByAltText("第 1 页")).toHaveAttribute("src"));
  });

  it("keeps webtoon placeholders while unloading distant images", async () => {
    const pages = Array.from({ length: 30 }, (_, idx) => ({ idx, path: `${idx}.jpg`, mime: "image/jpeg", width: 100, height: 100 }));
    const webtoonDetail = { ...detail, pages } as BookDetail;
    render(<ComicReader detail={webtoonDetail} settings={{ ...settings, mode: "webtoon" }} navigationRequest={null} onProgress={vi.fn()} onCurrentPageChange={vi.fn()} />);
    const content = document.querySelector<HTMLDivElement>(".reader-content")!;
    Object.defineProperty(content, "clientHeight", { configurable: true, value: 500 });
    content.getBoundingClientRect = () => ({ left: 0, right: 500, top: 0, bottom: 500, width: 500, height: 500, x: 0, y: 0, toJSON: () => ({}) });
    const pageNodes = Array.from(document.querySelectorAll<HTMLElement>(".comic-page"));
    pageNodes.forEach((node, page) => {
      node.getBoundingClientRect = () => {
        const top = page * 100 - content.scrollTop;
        return { left: 0, right: 500, top, bottom: top + 100, width: 500, height: 100, x: 0, y: top, toJSON: () => ({}) };
      };
    });
    content.dispatchEvent(new Event("scroll"));
    await waitFor(() => expect(document.querySelector('.comic-page[data-page="10"] img')).toBeInTheDocument());
    content.scrollTop = 2500;
    content.dispatchEvent(new Event("scroll"));
    await waitFor(() => expect(document.querySelector('.comic-page[data-page="0"] img')).not.toBeInTheDocument());
    expect(document.querySelectorAll(".comic-page")).toHaveLength(30);
    expect(document.querySelector('.comic-page[data-page="20"] img')).toBeInTheDocument();
    expect(document.querySelector('.comic-page[data-page="0"] .comic-page-placeholder')).toBeInTheDocument();
  });
});
