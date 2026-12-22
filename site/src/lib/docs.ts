import { getCollection, type CollectionEntry } from 'astro:content';

declare const __WINGS_VERSION__: string;

export type Locale = 'en' | 'zh';
export type Document = CollectionEntry<'docsEn'> | CollectionEntry<'docsZh'>;
export const repo = 'https://github.com/wings-lang/wings';
export const toolchainVersion = __WINGS_VERSION__;

const topics = {
  'getting-started': { en: 'Getting started', zh: '快速开始' },
  language: { en: 'Language', zh: '语言指南' },
  actors: { en: 'Actors and messages', zh: 'Actor 与消息' },
  applications: { en: 'Building applications', zh: '应用开发' },
  examples: { en: 'Examples', zh: '示例与项目' },
  internals: { en: 'Internals', zh: '内部原理' },
  benchmarks: { en: 'Benchmarks', zh: '性能与评测' },
  contributing: { en: 'Contributing', zh: '项目开发' },
};

export function withBase(route: string) {
  return import.meta.env.BASE_URL.replace(/\/$/, '') + route;
}

export function localePath(locale: Locale, route = '/') {
  return withBase(locale === 'zh' ? `/zh${route}` : route);
}

export function switchLocaleHref(pathname: string, locale: Locale) {
  const route = pathname.slice(withBase('').length).replace(/^\/zh\//, '/');
  return localePath(locale, route);
}

export function metadata(entry: Document) {
  const data = entry.rendered?.metadata?.frontmatter;
  if (!data?.title || !data.sections) throw new Error(`Missing document title or sections: ${entry.id}`);
  return data as { title: string; sections: string[] };
}

export async function directory(locale: Locale) {
  const entries = await getCollection(locale === 'zh' ? 'docsZh' : 'docsEn');
  const groups = Object.entries(topics).map(([id, name]) => {
    const pages = entries.filter(entry => entry.id === 'roadmap' ? id === 'contributing' : entry.id.startsWith(`${id}/`))
      .sort((left, right) => left.data.order - right.data.order)
      .map(entry => ({
        id: entry.id, title: metadata(entry).title, todo: entry.data.todo,
        href: localePath(locale, `/docs/${entry.id}/`),
      }));
    return { id, title: name[locale], href: localePath(locale, `/docs/${id}/`), pages };
  });
  if (groups.flatMap(group => group.pages).length !== entries.length) throw new Error('Unknown docs group');
  return { entries, groups };
}

export type Group = Awaited<ReturnType<typeof directory>>['groups'][number];

export async function docPaths(locale: Locale) {
  const { entries, groups } = await directory(locale);
  return [
    ...entries.map(entry => ({ params: { slug: entry.id }, props: { locale, entry, groups } })),
    ...groups.map(group => ({ params: { slug: group.id }, props: { locale, group } })),
  ];
}
