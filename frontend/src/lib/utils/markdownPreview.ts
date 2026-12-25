/**
 * Markdown → DOM for the editor preview (#945).
 *
 * Walks the syntax tree of the parser the editor already loads and builds
 * elements one by one. The text belongs to whoever can write the file, so it
 * never reaches an HTML parser: raw HTML shows as text, and no attribute but a
 * checked `href` is taken from it.
 */
import type { markdownLanguage } from '@codemirror/lang-markdown';

type Parser = typeof markdownLanguage.parser;
type SyntaxNode = ReturnType<Parser['parse']>['topNode'];

const LINK_PROTOCOLS = new Set(['http:', 'https:', 'mailto:']);

/** Deeper nesting is shown as text: thousands of `>` would overflow the stack. */
const MAX_DEPTH = 50;

const TAGS: Record<string, keyof HTMLElementTagNameMap> = {
	Paragraph: 'p',
	Blockquote: 'blockquote',
	BulletList: 'ul',
	ListItem: 'li',
	Emphasis: 'em',
	StrongEmphasis: 'strong',
	Strikethrough: 'del',
	Subscript: 'sub',
	Superscript: 'sup',
	SetextHeading1: 'h1',
	SetextHeading2: 'h2',
	Table: 'table'
};

/** Syntax that is not content. */
const HIDDEN = new Set(['LinkReference', 'LinkLabel', 'LinkTitle', 'Comment', 'CommentBlock']);

const ENTITIES: Record<string, string> = {
	amp: '&',
	lt: '<',
	gt: '>',
	quot: '"',
	apos: "'",
	nbsp: '\u00a0',
	copy: '©',
	reg: '®',
	mdash: '—',
	ndash: '–',
	hellip: '…'
};

function decodeEntity(entity: string): string {
	const body = entity.slice(1, -1);
	if (body[0] !== '#') return ENTITIES[body] ?? entity;
	const code = /^#x/i.test(body) ? parseInt(body.slice(2), 16) : parseInt(body.slice(1), 10);
	return code > 0 && code <= 0x10ffff ? String.fromCodePoint(code) : entity;
}

/** The address if it may become a link. Decoded first, so the check sees what
 *  the browser will. Relative targets have no meaning in here. */
function safeHref(raw: string): string | null {
	const address = raw
		.replace(/^<|>$/g, '')
		.replace(/\\([!-/:-@[-`{-~])/g, '$1')
		.replace(/&#?\w+;/g, decodeEntity);
	try {
		const url = new URL(address);
		return LINK_PROTOCOLS.has(url.protocol) ? url.href : null;
	} catch {
		return null;
	}
}

/** GFM links bare `www.…` and mail addresses too. */
function autolinkHref(text: string): string | null {
	if (/^www\./i.test(text)) return safeHref(`https://${text}`);
	return safeHref(text) ?? (/^[^\s:/]+@[^\s:/]+$/.test(text) ? safeHref(`mailto:${text}`) : null);
}

const labelKey = (label: string) => label.slice(1, -1).trim().replace(/\s+/g, ' ').toLowerCase();

export function renderMarkdown(source: string, parser: Parser): DocumentFragment {
	const text = (n: { from: number; to: number }) => source.slice(n.from, n.to);
	const references = new Map<string, string>();
	const top = parser.parse(source).topNode;

	top.cursor().iterate((n) => {
		if (n.name !== 'LinkReference') return;
		const label = n.node.getChild('LinkLabel');
		const url = n.node.getChild('URL');
		if (label && url && !references.has(labelKey(text(label)))) {
			references.set(labelKey(text(label)), text(url));
		}
	});

	function link(parent: Node, href: string): HTMLAnchorElement {
		const a = document.createElement('a');
		a.href = href;
		a.target = '_blank';
		a.rel = 'noopener noreferrer nofollow';
		parent.appendChild(a);
		return a;
	}

	/** Everything between `from` and `to`: child nodes, and the plain text between them. */
	function content(node: SyntaxNode, parent: Node, depth: number, from = node.from, to = node.to) {
		let at = from;
		for (let child = node.firstChild; child; child = child.nextSibling) {
			if (child.from < from) continue;
			if (child.to > to) break;
			parent.appendChild(document.createTextNode(source.slice(at, child.from)));
			render(child, parent, depth);
			at = child.to;
		}
		parent.appendChild(document.createTextNode(source.slice(at, to)));
	}

	/** Links and images. An image is a link to it: loading it would tell its
	 *  host who reads the file. */
	function linkOrImage(node: SyntaxNode, parent: Node, depth: number) {
		const [open, close] = node.getChildren('LinkMark');
		if (!open || !close) {
			parent.appendChild(document.createTextNode(text(node)));
			return;
		}
		const url = node.getChild('URL');
		const label = node.getChild('LinkLabel');
		const reference =
			label && text(label) !== '[]' ? text(label) : `[${source.slice(open.to, close.from)}]`;
		const target = url ? text(url) : references.get(labelKey(reference));
		if (target === undefined) {
			// `[x]` without a definition is just text.
			parent.appendChild(document.createTextNode(source.slice(node.from, open.to)));
			content(node, parent, depth, open.to, close.from);
			parent.appendChild(document.createTextNode(source.slice(close.from, node.to)));
			return;
		}
		const href = safeHref(target);
		content(node, href ? link(parent, href) : parent, depth, open.to, close.from);
	}

	function table(node: SyntaxNode, parent: Node, depth: number) {
		const row = document.createElement('tr');
		const tag = node.name === 'TableHeader' ? 'th' : 'td';
		let afterDelimiter = false;
		for (let child = node.firstChild; child; child = child.nextSibling) {
			const delimiter = child.name === 'TableDelimiter';
			// The parser has no node for an empty cell, only two `|` in a row.
			if (!delimiter || afterDelimiter) {
				const cell = document.createElement(tag);
				if (!delimiter) content(child, cell, depth);
				row.appendChild(cell);
			}
			afterDelimiter = delimiter;
		}
		parent.appendChild(row);
	}

	function render(node: SyntaxNode, parent: Node, depth: number) {
		const { name } = node;
		if (HIDDEN.has(name) || (name.endsWith('Mark') && name !== 'Mark')) return;
		if (depth > MAX_DEPTH) {
			parent.appendChild(document.createTextNode(text(node)));
			return;
		}
		const tag = name.startsWith('ATXHeading')
			? (`h${name.slice(-1)}` as keyof HTMLElementTagNameMap)
			: TAGS[name];
		if (tag) {
			const el = document.createElement(tag);
			content(node, el, depth + 1);
			parent.appendChild(el);
			return;
		}
		switch (name) {
			case 'OrderedList': {
				const ol = document.createElement('ol');
				const start = parseInt(text(node), 10);
				if (start !== 1) ol.start = start;
				content(node, ol, depth + 1);
				parent.appendChild(ol);
				return;
			}
			case 'FencedCode':
			case 'CodeBlock': {
				const pre = document.createElement('pre');
				const code = document.createElement('code');
				code.textContent = node.getChildren('CodeText').map(text).join('');
				pre.appendChild(code);
				parent.appendChild(pre);
				return;
			}
			case 'InlineCode': {
				const code = document.createElement('code');
				content(node, code, depth + 1);
				parent.appendChild(code);
				return;
			}
			case 'Link':
			case 'Image':
				linkOrImage(node, parent, depth + 1);
				return;
			case 'Autolink':
			case 'URL': {
				const address = text(node).replace(/^<|>$/g, '');
				const href = autolinkHref(address);
				(href ? link(parent, href) : parent).appendChild(document.createTextNode(address));
				return;
			}
			case 'TaskMarker': {
				const box = document.createElement('input');
				box.type = 'checkbox';
				box.disabled = true;
				box.checked = /x/i.test(text(node));
				parent.appendChild(box);
				return;
			}
			case 'TableHeader':
			case 'TableRow':
				table(node, parent, depth + 1);
				return;
			case 'TableDelimiter':
				return;
			case 'HorizontalRule':
				parent.appendChild(document.createElement('hr'));
				return;
			case 'HardBreak':
				parent.appendChild(document.createElement('br'));
				return;
			case 'Escape':
				parent.appendChild(document.createTextNode(text(node).slice(1)));
				return;
			case 'Entity':
				parent.appendChild(document.createTextNode(decodeEntity(text(node))));
				return;
			default:
				// `Task` holds content; raw HTML and anything unknown is text.
				if (name === 'Task') content(node, parent, depth + 1);
				else parent.appendChild(document.createTextNode(text(node)));
		}
	}

	const out = document.createDocumentFragment();
	content(top, out, 0);
	return out;
}
