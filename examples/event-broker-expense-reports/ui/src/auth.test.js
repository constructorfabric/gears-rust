import { afterEach, describe, expect, test, vi } from "vitest";
import {
  FetchDouble,
  KeycloakDouble,
  KeycloakModuleDouble,
  settle,
} from "./doubles.test-support.js";
import { SignInRequired, authorized, signIn } from "./auth.js";

vi.mock("keycloak-js", async () => {
  const doubles = await import("./doubles.test-support.js");
  return { default: doubles.KeycloakModuleDouble };
});

afterEach(() => {
  vi.unstubAllGlobals();
  KeycloakModuleDouble.calls = [];
});

describe("signIn", () => {
  test("sign in reads the settings without a token and starts Keycloak with PKCE and no login iframe", async () => {
    const calls = [];
    const fetch = new FetchDouble(calls);
    vi.stubGlobal("fetch", fetch.fetch);

    const signedIn = signIn();
    await settle();
    fetch.answer("/reports/v1/sign-in", 200, {
      url: "https://localhost:8443",
      realm: "expense-reports",
      client_id: "reports-web",
    });
    const keycloak = await signedIn;

    expect(keycloak).toBeInstanceOf(KeycloakModuleDouble);
    expect(calls).toStrictEqual([
      {
        call: "fetch",
        method: "GET",
        url: "/reports/v1/sign-in",
        headers: {},
      },
    ]);
    expect(KeycloakModuleDouble.calls).toStrictEqual([
      {
        call: "new Keycloak",
        config: {
          url: "https://localhost:8443",
          realm: "expense-reports",
          clientId: "reports-web",
        },
      },
      {
        call: "init",
        options: {
          onLoad: "login-required",
          pkceMethod: "S256",
          checkLoginIframe: false,
        },
      },
    ]);
  });
});

describe("authorized", () => {
  test("a failed refresh calls login and sends nothing", async () => {
    const calls = [];
    const fetch = new FetchDouble(calls);
    vi.stubGlobal("fetch", fetch.fetch);
    const keycloak = new KeycloakDouble(calls, {
      sub: "11000000-0000-4000-8000-000000000001",
      username: "alice",
    });
    keycloak.refreshFails = true;

    await expect(
      authorized(keycloak, "/reports/v1/tenant-activity"),
    ).rejects.toStrictEqual(new SignInRequired());

    expect(calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "login" },
    ]);
    expect(fetch.pendingUrls()).toStrictEqual([]);
  });
});
