import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";

export default defineConfig(({ command }) => ({
  // The native host serves the build under /assets/; Vite dev serves from its own root.
  base: command === "build" ? "/assets/" : "/",
  plugins: [react(), tailwindcss()],
  // Local data holds task and move worktrees, and Cargo writes build output under target/; neither may trigger a full reload.
  server: { watch: { ignored: ["**/.suplex/**", "**/target/**"] } },
  resolve: {
    alias: {
      "@": fileURLToPath(new URL(".", import.meta.url)),
    },
  },
  build: {
    outDir: "dist",
    emptyOutDir: true,
    cssCodeSplit: false,
    rollupOptions: {
      input: "main.tsx",
      output: {
        entryFileNames: "suplex-ui-[hash].js",
        chunkFileNames: "[name]-[hash].js",
        // Every Vite-emitted asset carries a content hash so CDNs and browsers can cache it as immutable
        // while keeping a single ES module URL between the entry script and lazy chunks.
        assetFileNames: (asset) => (asset.names.some((name) => name.endsWith(".css")) ? "suplex-ui-[hash].[ext]" : "[name]-[hash].[ext]"),
      },
    },
  },
}));
