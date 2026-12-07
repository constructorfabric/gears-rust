import Keycloak from "keycloak-js";

// The session ended and the browser is on its way to Keycloak's login page;
// the request was not sent.
export class SignInRequired extends Error {
  constructor() {
    super("sign-in required");
    this.name = "SignInRequired";
  }
}

// Reads where to sign in, then signs in on Keycloak's own login page
// (authorization code with PKCE). The token stays in the returned object, in
// memory; nothing here writes it to storage.
export async function signIn() {
  const answer = await fetch("/reports/v1/sign-in");
  if (answer.status !== 200) {
    throw new Error(`sign-in settings answered ${answer.status}`);
  }
  const settings = await answer.json();
  const keycloak = new Keycloak({
    url: settings.url,
    realm: settings.realm,
    clientId: settings.client_id,
  });
  await keycloak.init({
    onLoad: "login-required",
    pkceMethod: "S256",
    checkLoginIframe: false,
  });
  return keycloak;
}

// Sends a request with the user's token. A REST call needs a token with at
// least 30 s left; a feed open always takes a new one (`-1`), so the feed's
// lifetime ends inside the token's. When the refresh fails, the user signs in
// again and nothing is sent.
export async function authorized(keycloak, url, init = {}, { forFeed = false } = {}) {
  try {
    await keycloak.updateToken(forFeed ? -1 : 30);
  } catch {
    keycloak.login().catch(() => {});
    throw new SignInRequired();
  }
  return fetch(url, {
    ...init,
    headers: { ...init.headers, Authorization: `Bearer ${keycloak.token}` },
  });
}
