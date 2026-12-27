import { defineConfig } from 'astro/config';

export default defineConfig({
  trailingSlash: 'always',
  // Keeps spaces between text and links that sit on separate lines.
  compressHTML: false,
  // The API's Content-Security-Policy allows no inline scripts.
  vite: {
    build: { assetsInlineLimit: 0 },
    server: {
      proxy: { '/api': process.env.API_URL ?? 'http://127.0.0.1:8080' },
      fs: { allow: ['..'] },
    },
  },
});
