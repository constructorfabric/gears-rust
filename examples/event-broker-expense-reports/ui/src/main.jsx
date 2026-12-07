import { createRoot } from "react-dom/client";
import { App, activeRoute, pageRoot } from "./App.jsx";
import { signIn } from "./auth.js";
import { Page } from "./page.js";

const root = createRoot(document.getElementById("root"));

// The operational page's controller, built at the first operational render
// and kept across navigation: showing an info page only swaps what the root
// renders, the feeds and their checkpoints keep running underneath. The
// latest view is kept so navigating back re-renders without a restart.
let page = null;
let lastView = null;

const renderApp = (view) =>
  root.render(
    <App
      view={view}
      route={activeRoute(window.location.hash)}
      onSubmit={(travelCents, mealsCents) => page.submit(travelCents, mealsCents)}
      onSignOut={() => page.signOut(`${window.location.origin}/`)}
    />,
  );

// `Page`'s view callback: renders the operational page, unless an info page
// is showing - the update lands in `lastView` and renders when the user
// navigates back.
function renderView(view) {
  lastView = view;
  if (pageRoot(window.location.hash) === App) {
    renderApp(view);
  }
}

// Renders the page the location hash asks for; the `hashchange` listener
// calls it on every navigation. An info-page hash renders directly, with no
// sign-in and no controller; the operational hash signs in on the first
// visit and re-renders the running controller's last view afterwards.
async function show() {
  const Root = pageRoot(window.location.hash);
  const infoPage = Root !== App;
  document.body.classList.toggle("info-route", infoPage);
  if (infoPage) {
    root.render(<Root />);
    return;
  }
  if (page === null) {
    root.render(<p>Loading</p>);
    let keycloak;
    try {
      keycloak = await signIn();
    } catch {
      // The user may have navigated to an info page while sign-in was
      // pending; the error paragraph belongs to the operational route only,
      // and `page` staying null makes the next operational visit retry.
      if (pageRoot(window.location.hash) === App) {
        root.render(<p>Sign-in is not available. Reload the page to try again.</p>);
      }
      return;
    }
    page = new Page({
      keycloak,
      storage: window.localStorage,
      onChange: renderView,
    });
    // start() renders the first view through `renderView`
    page.start();
    return;
  }
  renderApp(lastView);
}

window.addEventListener("hashchange", show);
show();
