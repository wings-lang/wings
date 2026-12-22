import type { APIRoute } from 'astro';
import { getCollection } from 'astro:content';
import { directory, localePath, metadata } from '../../lib/docs';

export function getStaticPaths() {
  return ['en', 'zh'].map((locale) => ({ params: { locale } }));
}

export const GET: APIRoute = async ({ params }) => {
  const locale = params.locale === 'zh' ? 'zh' : 'en';
  const zh = locale === 'zh';
  const { entries, groups } = await directory(locale);
  const docRecords = groups.flatMap((group) =>
    group.pages.flatMap((page) => {
      const entry = entries.find((item) => item.id === page.id)!;
      const headings = entry.rendered?.metadata?.headings ?? [];
      return metadata(entry).sections.map((body, index) => {
        const heading = headings[index - 1];
        return {
          title: page.title,
          group: group.title,
          todo: page.todo,
          body,
          section: heading?.text ?? '',
          href: heading ? `${page.href}#${heading.slug}` : page.href,
        };
      });
    }),
  );

  const blogEntries = await getCollection(zh ? 'blogZh' : 'blogEn');
  const blogGroup = zh ? '博客' : 'Blog';
  const blogRecords = blogEntries.flatMap((entry) => {
    const href = localePath(locale, `/blog/${entry.id}/`);
    const headings = entry.rendered?.metadata?.headings ?? [];
    const fm = entry.rendered?.metadata?.frontmatter as { sections?: string[] } | undefined;
    const sections = fm?.sections ?? [entry.data.summary];
    return sections.map((body, index) => {
      const heading = headings[index - 1];
      return {
        title: entry.data.title,
        group: blogGroup,
        todo: false,
        body: index === 0 ? `${entry.data.summary} ${body}`.trim() : body,
        section: heading?.text ?? '',
        href: heading ? `${href}#${heading.slug}` : href,
      };
    });
  });

  return Response.json([...docRecords, ...blogRecords]);
};
