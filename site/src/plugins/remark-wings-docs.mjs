import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { visit } from 'unist-util-visit';

const root = fileURLToPath(new URL('../../../', import.meta.url));

function text(node) {
  return node.value ?? node.children?.map(text).join(node.type === 'paragraph' ? '' : ' ') ?? '';
}

export function remarkWingsDocs({ base = '/' } = {}) {
  return (tree, file) => {
    const first = tree.children[0];
    if (first?.type === 'heading' && first.depth === 1) {
      file.data.astro.frontmatter.title = text(tree.children.shift());
    }

    const sections = [''];
    for (const node of tree.children) {
      if (node.type === 'heading') sections.push('');
      else sections[sections.length - 1] += ` ${text(node)}`;
    }
    file.data.astro.frontmatter.sections = sections.map(section => section.replace(/\s+/g, ' ').trim());
    const example = tree.children.find(node => node.type === 'code' && node.lang === 'wings');
    if (example) file.data.astro.frontmatter.example = example.value;
    if (path.basename(path.dirname(file.path)) === 'benchmarks') {
      file.data.astro.frontmatter.tables = tree.children.filter(node => node.type === 'table')
        .map(table => table.children.map(row => row.children.map(text)));
    }

    visit(tree, 'link', node => {
      if (/^(?:[\w+.-]+:|#|\/)/.test(node.url)) return;
      const [filename, hash = ''] = node.url.split(/(?=#)/);
      const absolute = path.resolve(path.dirname(file.path), filename);
      const relative = path.relative(root, absolute).split(path.sep).join('/');
      const doc = relative.match(/^docs\/(zh\/)?(.+)\.md$/);
      if (doc) node.url = `${base}${doc[1] ?? ''}docs/${doc[2]}/${hash}`;
      else if (relative === 'README.md') node.url = base + hash;
      else if (relative === 'README.zh-CN.md') node.url = `${base}zh/${hash}`;
      else node.url = `https://github.com/wings-lang/wings/blob/main/${relative}${hash}`;
    });
  };
}
