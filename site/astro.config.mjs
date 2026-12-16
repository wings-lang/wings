import { defineConfig } from 'astro/config';
import { unified } from '@astrojs/markdown-remark';
import { remarkWingsDocs } from './src/plugins/remark-wings-docs.mjs';

const rawBase = process.env.ASTRO_BASE || '/';
const normalizedBase = rawBase === '/' ? '/' : `/${rawBase.replace(/^\/+|\/+$/g, '')}/`;
const moved = {
  product: 'getting-started/introduction', architecture: 'internals/architecture',
  runtime: 'internals', evaluation: 'benchmarks', publishing: 'contributing/publishing',
};

export default defineConfig({
  site: process.env.ASTRO_SITE || 'https://wings-lang.github.io',
  base: normalizedBase,
  trailingSlash: 'always',
  redirects: Object.fromEntries(['', '/zh'].flatMap(prefix => Object.entries(moved).map(([from, to]) => [
    `${prefix}/docs/${from}/`, `${normalizedBase.slice(0, -1)}${prefix}/docs/${to}/`,
  ]))),
  i18n: {
    defaultLocale: 'en',
    locales: ['en', 'zh'],
    routing: {
      prefixDefaultLocale: false,
    },
  },
  markdown: {
    processor: unified({ remarkPlugins: [[remarkWingsDocs, { base: normalizedBase }]] }),
    shikiConfig: {
      theme: 'github-dark-default',
      langAlias: {
        wings: 'rust',
      },
    },
  },
});
