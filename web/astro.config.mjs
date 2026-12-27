import { paraglideVitePlugin } from '@inlang/paraglide-js';
import { defineConfig } from 'astro/config';

export default defineConfig({
  trailingSlash: 'always',
  // Keeps spaces between text and links that sit on separate lines.
  compressHTML: false,
  // The API's Content-Security-Policy allows no inline scripts.
  vite: {
    plugins: [
      // Text from content/text/web. The options repeat the "text" script in package.json.
      paraglideVitePlugin({ project: './project.inlang', outdir: './src/paraglide', strategy: ['baseLocale'] }),
    ],
    build: { assetsInlineLimit: 0 },
    server: {
      proxy: { '/api': process.env.API_URL ?? 'http://127.0.0.1:8080' },
      fs: { allow: ['..'] },
    },
  },
});
