import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// The api serves the build as exactly two files, `/` and `/app.js`: the
// output names are fixed, the stylesheet stays inline in `index.html`, and
// the chunk `keycloak-js` loads on demand is inlined into `app.js`.
export default defineConfig({
  plugins: [react()],
  build: {
    assetsDir: "",
    rolldownOptions: {
      output: { entryFileNames: "app.js", codeSplitting: false },
    },
  },
  test: {
    environment: "node",
  },
});
