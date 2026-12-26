import { describe, expect, it } from 'vitest';
import { markdownLanguage } from '@codemirror/lang-markdown';
import { renderMarkdown } from './markdownPreview';

function render(source: string): HTMLDivElement {
	const el = document.createElement('div');
	el.appendChild(renderMarkdown(source, markdownLanguage.parser));
	return el;
}
/** Whitespace between blocks carries no meaning. */
const html = (source: string) => render(source).innerHTML.replace(/\s*\n\s*/g, '');

describe('renderMarkdown', () => {
	it.each([
		['# Title #', '<h1> Title </h1>'],
		['Title\n===', '<h1>Title</h1>'],
		['a **b** *c* ~~d~~ `e`', '<p>a <strong>b</strong> <em>c</em> <del>d</del> <code>e</code></p>'],
		['- a\n- b', '<ul><li> <p>a</p></li><li> <p>b</p></li></ul>'],
		['3. a', '<ol start="3"><li> <p>a</p></li></ol>'],
		['> a **b**', '<blockquote> <p>a <strong>b</strong></p></blockquote>'],
		['```js\nb < c\n```', '<pre><code>b &lt; c</code></pre>'],
		['a  \nb', '<p>a<br>b</p>'],
		['---', '<hr>'],
		['\\*a\\* &amp; &#65;', '<p>*a* &amp; A</p>'],
		['a <!-- hidden --> b', '<p>a  b</p>']
	])('%j', (source, expected) => {
		expect(html(source)).toBe(expected);
	});

	it('keeps the line breaks of a code block', () => {
		expect(render('```\na\n\n  b\n```').querySelector('code')?.textContent).toBe('a\n\n  b');
	});

	it('shows task boxes that cannot be clicked', () => {
		const boxes = [...render('- [x] a\n- [ ] b').querySelectorAll('input')];
		expect(boxes.map((b) => [b.type, b.checked, b.disabled])).toEqual([
			['checkbox', true, true],
			['checkbox', false, true]
		]);
	});

	it('keeps table columns aligned across empty cells', () => {
		const rows = [...render('| a | b | c |\n|---|---|---|\n| 1 |  | 3 |').querySelectorAll('tr')];
		expect(rows.map((r) => [...r.children].map((c) => c.textContent?.trim()))).toEqual([
			['a', 'b', 'c'],
			['1', '', '3']
		]);
	});

	it.each([
		['[a](https://e.org/x?b=1&amp;c=2 "t")', 'a', 'https://e.org/x?b=1&c=2'],
		['[a][ref]\n\n[ref]: https://e.org/', 'a', 'https://e.org/'],
		['[Ref][]\n\n[ref]: https://e.org/', 'Ref', 'https://e.org/'],
		['<https://e.org/>', 'https://e.org/', 'https://e.org/'],
		// The label must never decide where a link goes.
		['[https://bank.example](https://e.org/)', 'https://bank.example', 'https://e.org/'],
		[
			'[<https://bank.example>][r]\n\n[r]: https://e.org/',
			'https://bank.example',
			'https://e.org/'
		],
		// A badge: the link wins over the picture in it.
		['[![CI](https://e.org/b.svg)](https://e.org/ci)', 'CI', 'https://e.org/ci'],
		['![](https://e.org/a.png)', 'https://e.org/a.png', 'https://e.org/a.png'],
		['<me@e.org>', 'me@e.org', 'mailto:me@e.org'],
		['![alt](https://e.org/a.png)', 'alt', 'https://e.org/a.png']
	])('links %j', (source, label, href) => {
		const el = render(source);
		const a = el.querySelectorAll('a');
		expect(a).toHaveLength(1);
		expect(a[0].textContent).toBe(label);
		expect(a[0].href).toBe(href);
		expect(a[0].rel).toBe('noopener noreferrer nofollow');
		expect(a[0].target).toBe('_blank');
		expect(el.querySelector('img')).toBeNull();
	});

	it('leaves brackets without a definition alone', () => {
		expect(html('see [x] and [y][z]')).toBe('<p>see [x] and [y][z]</p>');
	});

	// The file may come from anyone with write access to a shared folder.
	it.each([
		'<script>alert(1)</script>',
		'<img src=x onerror=alert(1)>',
		'a <b onclick="alert(1)">b</b>',
		'<svg/onload=alert(1)>',
		'[a](javascript:alert(1))',
		'[a](JaVaScRiPt:alert(1))',
		'[a](java&#115;cript:alert(1))',
		'[a](javascript&colon;alert(1))',
		'[a](\\javascript:alert(1))',
		'[a](<\tjavascript:alert(1)>)',
		'[a](data:text/html,<script>alert(1)</script>)',
		'[a](vbscript:x)',
		'[a](file:///etc/passwd)',
		'[a](blob:https://e.org/x)',
		`[a](https://e.org/${'c'.repeat(3000)})`,
		'[a](//evil.example/x)',
		'[a](/api/auth/logout)',
		'[a][r]\n\n[r]: javascript:alert(1)',
		'<javascript:alert(1)>',
		'![x](javascript:alert(1))',
		'![x" onerror="alert(1)](data:image/svg+xml,x)',
		'```"><script>alert(1)</script>\nx\n```',
		'| <script>alert(1)</script> |\n|---|\n| <img src=x onerror=alert(1)> |'
	])('stays inert: %j', (source) => {
		const el = render(source);
		const allowed = /^(P|TABLE|TR|TH|TD|PRE|CODE)$/;
		for (const node of el.querySelectorAll('*')) {
			expect(node.tagName).toMatch(allowed);
			expect(node.attributes).toHaveLength(0);
		}
	});

	it('reads CRLF files like any other', () => {
		const table = '| a |\n|---|\n| b  |\n\nx  \ny';
		expect(render(table.replaceAll('\n', '\r\n')).innerHTML).toBe(render(table).innerHTML);
		expect(render(table).querySelector('td')).not.toBeNull();
	});

	it('leaves unknown and impossible entities as they are', () => {
		const text = '&constructor; &__proto__; &#x110000; &#0;';
		expect(render(text).textContent).toBe(text);
	});

	// The first two took 9 seconds and more at this size; the test timeout is 5.
	it.each([
		['parentheses', `http://a.b/${'('.repeat(33_000)}${')'.repeat(66_000)}`],
		['entities', `http://a.b/${'&a;'.repeat(60_000)}`],
		['addresses', 'www.a.b '.repeat(20_000)],
		['a long reference', `[a]: http://a.b/${'c'.repeat(100_000)}\n\n${'[a] '.repeat(20_000)}`]
	])('renders %s in reasonable time', (_name, source) => {
		expect(render(source).textContent).not.toBe('');
	});

	it('survives extreme nesting', () => {
		expect(render(`${'>'.repeat(5000)} deep`).textContent).toContain('deep');
		expect(render(`${'['.repeat(3000)}a${'](x)'.repeat(3000)}`).textContent).toContain('a');
	});
});
