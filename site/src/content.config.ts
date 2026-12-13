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

const blogEn = defineCollection({
  loader: glob({ pattern: '*.md', base: '../blog' }),
  schema: z.object({}).passthrough(),
});

const blogZh = defineCollection({
  loader: glob({ pattern: '*.md', base: '../blog/zh' }),
  schema: z.object({}).passthrough(),
});

export const collections = { docsEn, docsZh, blogEn, blogZh };
