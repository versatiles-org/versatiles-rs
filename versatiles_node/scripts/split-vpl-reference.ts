/**
 * Splits the VPL reference into one Markdown file per operation, for the
 * documentation site.
 *
 * `versatiles_pipeline/README.md` is a single page, because it is also the text
 * of `versatiles help pipeline`. Its structure is:
 *
 *     # VersaTiles Pipeline      introduction, with a list under "## Operations"
 *     # READ operations          one "## from_…" per operation
 *     # TRANSFORM operations     one "## …" per operation
 */

import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

interface Operation {
	name: string;
	lines: string[];
}

interface Group {
	title: string;
	operations: Operation[];
}

interface SplitReference {
	/** The introduction, with a table of all operations. */
	index: string;
	/** One file per operation, in the order of the reference. */
	operations: string[];
}

/** Writes the pages of the reference `source` to `folder` and returns their paths. */
export function splitVplReference(source: string, folder: string): SplitReference {
	const { introduction, groups } = parse(readFileSync(source, 'utf8'));
	const operations = groups.flatMap((group) => group.operations);
	const names = new Set(operations.map(({ name }) => name));

	// In the reference, every link to an operation or a section is an anchor.
	// TypeDoc turns a link to a file into one to its page, and reports it if the
	// file or the anchor doesn't exist.
	const write = (name: string, lines: string[]): string => {
		const path = join(folder, `${name}.md`);
		const text = lines
			.join('\n')
			.replace(/\]\(#([^)]+)\)/g, (_link, anchor: string) => {
				return names.has(anchor) ? `](${anchor}.md)` : `](index.md#${anchor})`;
			})
			// An operation that is only mentioned is on another page now, so link it.
			// Not `filter`, which is also the name of a parameter.
			.replace(/(?<!\[)`(\w+_\w+)`/g, (code, word: string) => {
				return names.has(word) && word !== name ? `[${code}](${word}.md)` : code;
			});
		writeFileSync(path, `${text}\n`);
		return path;
	};

	return {
		index: write('index', withOperationTables(introduction, groups)),
		operations: operations.map(({ name, lines }) => write(name, [`# ${name}`, '', ...lines])),
	};
}

function parse(reference: string): { introduction: string[]; groups: Group[] } {
	const introduction: string[] = [];
	const groups: Group[] = [];
	let inCodeBlock = false;

	for (const line of reference.split('\n')) {
		if (line.trimStart().startsWith('```')) inCodeBlock = !inCodeBlock;
		const [, level, title] = (!inCodeBlock && /^(#+) (.+)$/.exec(line)) || [];
		const group = groups.at(-1);
		const operation = group?.operations.at(-1);

		if (level === '#' && introduction.length > 0) {
			groups.push({ title, operations: [] });
		} else if (!group) {
			introduction.push(line);
		} else if (level === '##') {
			group.operations.push({ name: title, lines: [] });
		} else if (!inCodeBlock && (line === '---' || (line === '' && !operation?.lines.length))) {
			// The rules between operations, and the empty line below a title.
		} else if (!operation) {
			throw new Error(`The text below "# ${group.title}" belongs to no operation, so no page would show it: ${line}`);
		} else {
			// The operation's name becomes the title of a page, so its sections move up.
			operation.lines.push(level ? line.slice(1) : line);
		}
	}

	if (groups.length === 0 || groups.some(({ operations }) => operations.length === 0)) {
		throw new Error('The VPL reference has no operations below its "# … operations" headings');
	}
	return { introduction, groups };
}

/** Replaces the plain list of names under "## Operations" by a table per group. */
function withOperationTables(introduction: string[], groups: Group[]): string[] {
	const start = introduction.indexOf('## Operations');
	const end = introduction.findIndex((line, index) => index > start && line.startsWith('## '));
	if (start < 0 || end < 0) throw new Error('The VPL reference has no "## Operations" section');

	const tables = groups.flatMap(({ title, operations }) => [
		`### ${title}`,
		'',
		'| Operation | Description |',
		'| --- | --- |',
		// The first line of an operation is its summary, see tests/docs_style.rs.
		...operations.map(({ name, lines }) => `| [\`${name}\`](#${name}) | ${lines[0].replaceAll('|', '\\|')} |`),
		'',
	]);
	return [...introduction.slice(0, start + 1), '', ...tables, ...introduction.slice(end)];
}
