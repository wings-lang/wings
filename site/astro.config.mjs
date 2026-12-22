import { defineConfig } from 'astro/config';
import { unified } from '@astrojs/markdown-remark';
import { readFileSync } from 'node:fs';
import { remarkWingsDocs } from './src/plugins/remark-wings-docs.mjs';

const wingsGrammar = JSON.parse(
  readFileSync(new URL('./src/grammars/wings.tmLanguage.json', import.meta.url), 'utf8'),
);
const cargoToml = readFileSync(new URL('../Cargo.toml', import.meta.url), 'utf8');
const workspaceVersion = cargoToml.match(/\[workspace\.package\][\s\S]*?^version\s*=\s*"([^"]+)"/m)?.[1];
if (!workspaceVersion) throw new Error('Unable to read workspace.package.version from Cargo.toml');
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
  vite: {
    define: {
      __WINGS_VERSION__: JSON.stringify(workspaceVersion),
    },
  },
  markdown: {
    processor: unified({ remarkPlugins: [[remarkWingsDocs, { base: normalizedBase }]] }),
    shikiConfig: {
      themes: {
        light: 'github-light-default',
        dark: 'github-dark-default',
      },
      langs: [wingsGrammar],
    },
  },
});
