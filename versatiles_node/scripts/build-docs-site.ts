/**
 * Builds the documentation site, https://versatiles.org/versatiles-rs/, in `docs/`.
 *
 * The site is one overview page and one folder per section, all rendered by
 * TypeDoc, which also renders plain Markdown. `.github/workflows/docs.yml`
 * publishes it with every release. The Rust API is only linked, because docs.rs
 * already builds it for every release.
 *
 * To add a section, add it to `SECTIONS` and to `docs-overview.md`.
 */

import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { Application, type TypeDocOptions } from 'typedoc';
import { splitVplReference } from './split-vpl-reference.js';

const SITE_URL = 'https://versatiles.org/versatiles-rs';

// Generated from the operations themselves, and CI fails if it is stale.
const VPL_REFERENCE = '../versatiles_pipeline/README.md';
const vplFolder = mkdtempSync(join(tmpdir(), 'versatiles-vpl-'));
const vplPages = splitVplReference(VPL_REFERENCE, vplFolder);

// The overview has to come first: TypeDoc empties a section's output folder
// before writing to it, and the overview's folder contains all the others.
const SECTIONS: Partial<TypeDocOptions>[] = [
	{
		name: 'VersaTiles Reference',
		entryPoints: [],
		readme: 'scripts/docs-overview.md',
		out: 'docs',
	},
	{
		name: 'VersaTiles VPL',
		entryPoints: [],
		readme: vplPages.index,
		projectDocuments: vplPages.operations,
		// Puts an operation at `vpl/<name>.html` instead of `vpl/documents/<name>.html`.
		router: 'structure',
		out: 'docs/vpl',
	},
	{
		name: 'VersaTiles Node.js',
		entryPoints: ['./index.d.ts'],
		readme: 'README.md',
		out: 'docs/node',
		exclude: ['**/node_modules/**', '**/*.test.ts'],
		excludePrivate: true,
		excludeProtected: false,
		excludeInternal: true,
		categorizeByGroup: true,
		sort: ['source-order'],
		kindSortOrder: ['Class', 'Interface', 'Function', 'TypeAlias', 'Enum'],
		navigation: { includeCategories: true, includeGroups: true },
		groupOrder: ['Classes', 'Interfaces', 'Type Aliases', 'Functions'],
	},
];

const SHARED_OPTIONS: Partial<TypeDocOptions> = {
	includeVersion: true,
	searchInComments: true,
	searchInDocuments: true,
	ignoredHighlightLanguages: ['vpl', 'mermaid'],
	// No "Member Visibility" checkboxes: no member of the Node.js API is protected,
	// inherited or external, and the other sections have no members at all.
	visibilityFilters: {},
	markdownItLoader: keepCodeInHeadings,
	// Absolute, because TypeDoc writes them unchanged into pages of every depth.
	navigationLinks: {
		Overview: `${SITE_URL}/`,
		VPL: `${SITE_URL}/vpl/`,
		'Node.js': `${SITE_URL}/node/`,
		Rust: 'https://docs.rs/versatiles',
		GitHub: 'https://github.com/versatiles-org/versatiles-rs',
	},
};

interface MarkdownToken {
	type: string;
	content: string;
	children: MarkdownToken[] | null;
}

interface MarkdownParser {
	core: {
		ruler: {
			push(
				name: string,
				rule: (state: {
					tokens: MarkdownToken[];
					Token: new (type: string, tag: string, nesting: number) => MarkdownToken;
				}) => void,
			): void;
		};
	};
}

/**
 * Makes TypeDoc see the code in a heading.
 *
 * TypeDoc takes a heading's anchor and its "On This Page" entry from the text
 * tokens only. A heading such as "### `class TileSource`" has none, so it got an
 * empty entry and the anchor `#_-5`. Giving each code token a text child makes
 * its content count, and leaves the page alone, as a code token is rendered from
 * its own content.
 */
function keepCodeInHeadings(parser: MarkdownParser): void {
	parser.core.ruler.push('code_in_headings', (state) => {
		state.tokens.forEach((token, index) => {
			if (token.type !== 'heading_open') return;
			for (const child of state.tokens[index + 1].children ?? []) {
				if (child.type !== 'code_inline') continue;
				const text = new state.Token('text', '', 0);
				text.content = child.content;
				child.children = [text];
			}
		});
	});
}

async function buildSection(options: Partial<TypeDocOptions>): Promise<void> {
	const app = await Application.bootstrapWithPlugins({ ...SHARED_OPTIONS, ...options });

	const project = await app.convert();
	if (project) {
		app.validate(project);
		await app.generateOutputs(project);
	}

	// A warning is a dead link or an unknown code language, so it fails the build.
	if (!project || app.logger.hasErrors() || app.logger.hasWarnings()) {
		throw new Error(`TypeDoc reported problems in "${options.name}", see above`);
	}
}

try {
	for (const section of SECTIONS) {
		await buildSection(section);
	}
} finally {
	rmSync(vplFolder, { recursive: true });
}
