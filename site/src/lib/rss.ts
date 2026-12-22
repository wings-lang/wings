import { getCollection } from 'astro:content';
import { type Locale, localePath } from './docs';

function xmlEscape(value: string) {
  return value.replace(/[&<>"']/g, (ch) => ({
    '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&apos;',
  }[ch]!));
}

export async function buildBlogRss(locale: Locale, site: URL | undefined) {
  const zh = locale === 'zh';
  const posts = (await getCollection(zh ? 'blogZh' : 'blogEn'))
    .slice()
    .sort((a, b) => b.data.date.localeCompare(a.data.date));

  const blogUrl = new URL(localePath(locale, '/blog/'), site).href;
  const feedUrl = new URL(localePath(locale, '/blog/rss.xml'), site).href;
  const title = zh ? 'Wings 工程博客' : 'Wings Engineering Blog';
  const description = zh
    ? '关于 Wings 编译器与运行时设计取舍的深度笔记。'
    : 'In-depth notes on design trade-offs in the Wings compiler and runtime.';

  const items = posts.map((post) => {
    const link = new URL(localePath(locale, `/blog/${post.id}/`), site).href;
    const pubDate = new Date(`${post.data.date}T00:00:00Z`).toUTCString();
    return [
      '    <item>',
      `      <title>${xmlEscape(post.data.title)}</title>`,
      `      <link>${xmlEscape(link)}</link>`,
      `      <guid isPermaLink="true">${xmlEscape(link)}</guid>`,
      `      <pubDate>${pubDate}</pubDate>`,
      `      <description>${xmlEscape(post.data.summary)}</description>`,
      '    </item>',
    ].join('\n');
  });

  const xml = [
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom">',
    '  <channel>',
    `    <title>${xmlEscape(title)}</title>`,
    `    <link>${xmlEscape(blogUrl)}</link>`,
    `    <description>${xmlEscape(description)}</description>`,
    `    <language>${zh ? 'zh-CN' : 'en'}</language>`,
    `    <atom:link href="${xmlEscape(feedUrl)}" rel="self" type="application/rss+xml" />`,
    ...items,
    '  </channel>',
    '</rss>',
  ].join('\n') + '\n';

  return new Response(xml, {
    headers: { 'Content-Type': 'application/rss+xml; charset=utf-8' },
  });
}
