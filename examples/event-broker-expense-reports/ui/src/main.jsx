import { createRoot } from "react-dom/client";
import { App } from "./App.jsx";
import { signIn } from "./auth.js";
import { Page } from "./page.js";

const root = createRoot(document.getElementById("root"));

async function main() {
  root.render(<p>Loading</p>);
  let keycloak;
  try {
    keycloak = await signIn();
  } catch {
    root.render(<p>Sign-in is not available. Reload the page to try again.</p>);
    return;
  }
  const page = new Page({
    keycloak,
    storage: window.localStorage,
    onChange: (view) =>
      root.render(
        <App
          view={view}
          onSubmit={(travelCents, mealsCents) => page.submit(travelCents, mealsCents)}
          onSignOut={() => page.signOut(`${window.location.origin}/`)}
        />,
      ),
  });
  page.start();
}

main();
