import { execFileSync } from "node:child_process";
import { resolve } from "node:path";
import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

function git(...args: string[]): string | null {
  try {
    const output = execFileSync("git", args, {
      cwd: import.meta.dirname,
      stdio: ["ignore", "pipe", "ignore"],
    });
    return output.toString().trim() || null;
  } catch {
    return null;
  }
}

const clean = git("status", "--porcelain", "--untracked-files=no") === null;
const tag = clean ? git("describe", "--tags", "--exact-match", "--match", "v*", "HEAD") : null;
const commit = git("rev-parse", "--short=7", "HEAD");
const build = tag ?? (commit ? `snapshot · ${commit}` : "snapshot");

// The Platform serves the console from /console/: /console is login, /console/
// is the application, and setup.html is the public page a device sees over
// plain HTTP before it can log in.
export default defineConfig({
  base: "/console/",
  define: {
    "import.meta.env.SELF_HOST_BUILD": JSON.stringify(build),
  },
  plugins: [react()],
  build: {
    outDir: "dist",
    emptyOutDir: true,
    rollupOptions: {
      input: {
        index: resolve(import.meta.dirname, "index.html"),
        login: resolve(import.meta.dirname, "login.html"),
        setup: resolve(import.meta.dirname, "setup.html"),
      },
    },
  },
  server: {
    // `npm run dev` talks to a `self-host serve` on the default port, so the
    // console can be developed against real applications.
    proxy: Object.fromEntries(
      [
        "/health",
        "/events",
        "/virtual-machines",
        "/apps",
        "/system",
        "/bootstrap",
        "/compose",
        "/api-keys",
        "/settings",
        "/custom-images",
        "/metrics",
      ].map((path) => [
        path,
        { target: "http://127.0.0.1:3721", changeOrigin: true, ws: true },
      ]),
    ),
  },
});
