import { defineCollection } from 'astro:content';
import { z } from 'astro/zod';
import { glob } from 'astro/loaders';

const docSchema = z.object({
  order: z.number().int().positive(),
  todo: z.boolean().default(false),
});

const docsEn = defineCollection({
  loader: glob({ pattern: ['**/*.md', '!zh/**'], base: '../docs' }),
  schema: docSchema,
});

const docsZh = defineCollection({
  loader: glob({ pattern: '**/*.md', base: '../docs/zh' }),
  schema: docSchema,
});

const blogSchema = z.object({
  title: z.string(),
  date: z.string().regex(/^\d{4}-\d{2}-\d{2}$/),
  summary: z.string(),
});

const blogEn = defineCollection({
  loader: glob({ pattern: '*.md', base: '../blog' }),
  schema: blogSchema,
});

const blogZh = defineCollection({
  loader: glob({ pattern: '*.md', base: '../blog/zh' }),
  schema: blogSchema,
});

export const collections = { docsEn, docsZh, blogEn, blogZh };
