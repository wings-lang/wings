import type { APIRoute } from 'astro';
import { directory, metadata } from '../../lib/docs';

export function getStaticPaths() {
  return ['en', 'zh'].map(locale => ({ params: { locale } }));
}

export const GET: APIRoute = async ({ params }) => {
  const { entries, groups } = await directory(params.locale === 'zh' ? 'zh' : 'en');
  const records = groups.flatMap(group => group.pages.flatMap(page => {
    const entry = entries.find(item => item.id === page.id)!;
    const headings = entry.rendered?.metadata?.headings ?? [];
    return metadata(entry).sections.map((body, index) => {
      const heading = headings[index - 1];
      return {
        title: page.title, group: group.title, todo: page.todo, body,
        section: heading?.text ?? '', href: heading ? `${page.href}#${heading.slug}` : page.href,
      };
    });
  }));
  return Response.json(records);
};
