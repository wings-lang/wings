import type { APIRoute } from 'astro';
import { buildBlogRss } from '../../../lib/rss';

export const GET: APIRoute = ({ site }) => buildBlogRss('zh', site);
