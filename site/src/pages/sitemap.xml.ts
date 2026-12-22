import type { APIRoute } from 'astro';
import { getCollection } from 'astro:content';
import { directory, localePath } from '../lib/docs';

function xmlEscape(value: string) {
  return value.replace(/[&<>"']/g, (ch) => ({
    '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&apos;',
  }[ch]!));
}

export const GET: APIRoute = async ({ site }) => {
  const [{ entries: enDocs, groups: enGroups }, blogEn] = await Promise.all([
    directory('en'),
    getCollection('blogEn'),
  ]);

  const routes = [
    '/',
    '/docs/',
    '/blog/',
    ...enGroups.map((group) => `/docs/${group.id}/`),
    ...enDocs.map((entry) => `/docs/${entry.id}/`),
    ...blogEn.map((post) => `/blog/${post.id}/`),
  ];

  const urls = routes.flatMap((route) => {
    const enHref = new URL(localePath('en', route), site).href;
    const zhHref = new URL(localePath('zh', route), site).href;
    const alternates =
      `    <xhtml:link rel="alternate" hreflang="en" href="${xmlEscape(enHref)}" />\n` +
      `    <xhtml:link rel="alternate" hreflang="zh-CN" href="${xmlEscape(zhHref)}" />\n` +
      `    <xhtml:link rel="alternate" hreflang="x-default" href="${xmlEscape(enHref)}" />`;
    return [enHref, zhHref].map(
      (loc) => `  <url>\n    <loc>${xmlEscape(loc)}</loc>\n${alternates}\n  </url>`,
    );
  });

  const body =
    '<?xml version="1.0" encoding="UTF-8"?>\n' +
    '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9" xmlns:xhtml="http://www.w3.org/1999/xhtml">\n' +
    urls.join('\n') +
    '\n</urlset>\n';

  return new Response(body, {
    headers: { 'Content-Type': 'application/xml; charset=utf-8' },
  });
};
