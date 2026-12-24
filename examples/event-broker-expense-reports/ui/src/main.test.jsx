import { describe, expect, test, vi } from "vitest";
import { ArchitecturePage } from "./App.jsx";

// The render calls the entry's root received, in order; the module-level
// `createRoot` runs at main.jsx's import, so the root is a recording double
// and the whole flow is driven without a DOM (the vitest env is `node`).
const rootDouble = vi.hoisted(() => ({ renders: [] }));

// The sign-in promise the entry awaits on the operational first visit, held
// so the test decides when it rejects.
const signInDouble = vi.hoisted(() => ({ pending: null }));

vi.mock("react-dom/client", () => ({
  createRoot: () => ({
    render: (view) => {
      rootDouble.renders.push(view);
    },
    unmount: () => {},
  }),
}));

vi.mock("./auth.js", () => ({
  signIn: () => signInDouble.pending.promise,
}));

const deferred = () => {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
};

// The hashchange listener the entry registered, found on the window double.
const listeners = [];

vi.stubGlobal("document", {
  getElementById: () => ({}),
  body: { classList: { toggle: () => {} } },
});
vi.stubGlobal("window", {
  location: { hash: "" },
  addEventListener: (type, fn) => {
    if (type === "hashchange") {
      listeners.push(fn);
    }
  },
  localStorage: {},
});

// Runs every pending microtask without touching timers, so the sign-in
// rejection's catch block is reached deterministically.
const flushMicrotasks = async () => {
  for (let i = 0; i < 10; i += 1) {
    await Promise.resolve();
  }
};

describe("main", () => {
  test("a sign-in failure while an info page is showing does not clobber the info page", async () => {
    signInDouble.pending = deferred();
    await import("./main.jsx");

    // The operational first visit renders Loading while sign-in is pending.
    expect(rootDouble.renders).toHaveLength(1);
    expect(rootDouble.renders[0].type).toBe("p");
    expect(rootDouble.renders[0].props.children).toBe("Loading");

    // The user navigates to an info page while sign-in is still pending.
    window.location.hash = "#/architecture";
    listeners[0]();
    expect(rootDouble.renders).toHaveLength(2);
    expect(rootDouble.renders[1].type).toBe(ArchitecturePage);

    // Sign-in then rejects: the info page stays up, no error paragraph on
    // top of it. The next operational visit retries sign-in (`page` is
    // still null, so `show()` re-enters the sign-in path).
    signInDouble.pending.reject(new Error("sign-in settings answered 503"));
    await flushMicrotasks();
    expect(rootDouble.renders).toHaveLength(2);
    expect(
      rootDouble.renders.some(
        (view) =>
          view.type === "p" &&
          String(view.props.children).includes("Sign-in is not available"),
      ),
    ).toBe(false);
  });
});
