import { afterEach, describe, expect, it, vi } from "vitest";
import { api, ApiError, fetchWithTimeout, SESSION_EXPIRED_EVENT } from "./api";

afterEach(() => {
  vi.restoreAllMocks();
});

describe("API 401 session expiration handling", () => {
  it("dispatches session-expired event on 401 from authenticated endpoints", async () => {
    const onExpired = vi.fn();
    window.addEventListener(SESSION_EXPIRED_EVENT, onExpired);
    vi.spyOn(globalThis, "fetch").mockResolvedValueOnce(
      new Response(JSON.stringify({ error: { code: "invalid_credentials", message: "expired" } }), {
        status: 401,
        headers: { "Content-Type": "application/json" },
      }),
    );

    await expect(api.home()).rejects.toBeInstanceOf(ApiError);
    expect(onExpired).toHaveBeenCalledTimes(1);

    window.removeEventListener(SESSION_EXPIRED_EVENT, onExpired);
  });

  it("does not dispatch session-expired event on 401 from /session login", async () => {
    const onExpired = vi.fn();
    window.addEventListener(SESSION_EXPIRED_EVENT, onExpired);
    vi.spyOn(globalThis, "fetch").mockResolvedValueOnce(
      new Response(JSON.stringify({ error: { code: "invalid_credentials", message: "bad password" } }), {
        status: 401,
        headers: { "Content-Type": "application/json" },
      }),
    );

    await expect(api.login("moth", "wrong password")).rejects.toBeInstanceOf(ApiError);
    expect(onExpired).not.toHaveBeenCalled();

    window.removeEventListener(SESSION_EXPIRED_EVENT, onExpired);
  });

  it("dispatches session-expired event on 401 from binary publication fetches", async () => {
    const onExpired = vi.fn();
    window.addEventListener(SESSION_EXPIRED_EVENT, onExpired);
    vi.spyOn(globalThis, "fetch").mockResolvedValueOnce(new Response(null, { status: 401 }));

    const response = await fetchWithTimeout("/api/v1/publications/1/file");
    expect(response.status).toBe(401);
    expect(onExpired).toHaveBeenCalledTimes(1);

    window.removeEventListener(SESSION_EXPIRED_EVENT, onExpired);
  });
});
