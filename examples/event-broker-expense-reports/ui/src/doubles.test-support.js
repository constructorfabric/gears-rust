// Recording stand-ins for the browser pieces the page talks to: `fetch`,
// the browser storage and the `keycloak-js` instance. Each records every call it
// gets, in order, so a test can compare the whole list.

// Waits until every promise chain the page started has run as far as it can
// without a new answer from a double.
export function settle() {
  return new Promise((resolve) => setImmediate(resolve));
}

// A signed-in `keycloak-js` instance. It starts with `token-1`; a refresh
// that must give a new token (`updateToken(-1)`) hands out the next one.
export class KeycloakDouble {
  constructor(calls, { sub, username }) {
    this.calls = calls;
    this.tokenParsed = { sub, preferred_username: username };
    this.issued = ["token-1"];
    this.token = "token-1";
    this.refreshFails = false;
  }

  updateToken(minValidity) {
    this.calls.push({ call: "updateToken", minValidity });
    if (this.refreshFails) {
      return Promise.reject(new Error("the SSO session ended"));
    }
    if (minValidity === -1) {
      this.token = `token-${this.issued.length + 1}`;
      this.issued.push(this.token);
    }
    return Promise.resolve(true);
  }

  login() {
    this.calls.push({ call: "login" });
    return Promise.resolve();
  }

  logout(options) {
    this.calls.push({ call: "logout", options });
    return Promise.resolve();
  }
}

// The `keycloak-js` default export, for `vi.mock("keycloak-js")`: records the
// construction and `init`, and keeps every instance it made.
export class KeycloakModuleDouble {
  static calls = [];

  constructor(config) {
    KeycloakModuleDouble.calls.push({ call: "new Keycloak", config });
  }

  init(options) {
    KeycloakModuleDouble.calls.push({ call: "init", options });
    return Promise.resolve(true);
  }
}

// A feed body the test writes to: chunks of text, then an end or an error.
// Aborting the request errors it, as a browser's `fetch` does.
export class FeedBody {
  constructor(signal) {
    this.readable = new ReadableStream({
      start: (controller) => {
        this.controller = controller;
      },
    });
    signal.addEventListener("abort", () =>
      this.controller.error(new DOMException("aborted", "AbortError")),
    );
  }

  write(text) {
    this.controller.enqueue(new TextEncoder().encode(text));
  }

  end() {
    this.controller.close();
  }

  fail() {
    this.controller.error(new TypeError("network error"));
  }
}

// `fetch`: records the method, URL, headers and JSON body of each request in
// the shared call list and holds it until the test answers it by URL, oldest
// first. Keeps every request's abort signal, answered or not.
export class FetchDouble {
  constructor(calls) {
    this.calls = calls;
    this.pending = [];
    this.requests = [];
    this.fetch = (url, init = {}) => {
      this.requests.push({ url, signal: init.signal });
      const call = {
        call: "fetch",
        method: init.method ?? "GET",
        url,
        headers: { ...init.headers },
      };
      if (init.body !== undefined) {
        call.body = JSON.parse(init.body);
      }
      this.calls.push(call);
      return new Promise((resolve, reject) =>
        this.pending.push({ url, signal: init.signal, resolve, reject }),
      );
    };
  }

  pendingUrls() {
    return this.pending.map((request) => request.url);
  }

  // The URLs of the requests whose signal is aborted, in request order.
  abortedUrls() {
    return this.requests
      .filter((request) => request.signal?.aborted === true)
      .map((request) => request.url);
  }

  answer(url, status, body) {
    this.#take(url).resolve({ status, json: () => Promise.resolve(body) });
  }

  answerFeed(url) {
    const request = this.#take(url);
    const body = new FeedBody(request.signal);
    request.resolve({ status: 200, body: body.readable });
    return body;
  }

  reject(url) {
    this.#take(url).reject(new TypeError("network error"));
  }

  #take(url) {
    const index = this.pending.findIndex((request) => request.url === url);
    if (index === -1) {
      throw new Error(`no request to ${url} is waiting`);
    }
    return this.pending.splice(index, 1)[0];
  }
}

// The browser storage: a map that records every read and write.
export class StorageDouble {
  constructor(entries = {}) {
    this.items = new Map(Object.entries(entries));
    this.log = [];
  }

  getItem(key) {
    this.log.push({ call: "getItem", key });
    return this.items.has(key) ? this.items.get(key) : null;
  }

  setItem(key, value) {
    this.log.push({ call: "setItem", key, value });
    this.items.set(key, value);
  }

  removeItem(key) {
    this.log.push({ call: "removeItem", key });
    this.items.delete(key);
  }
}
