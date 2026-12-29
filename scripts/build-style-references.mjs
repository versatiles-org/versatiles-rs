// Writes testdata/style-library/references.json: a hash of the styles that Node.js
// builds with our copy of @versatiles/style, for every theme and for the
// satellite map. The test `styles_are_the_same_as_in_node` builds them in the
// embedded engine and compares.
//
// With the path of a `styles.tar.gz` from versatiles-style, it also writes
// testdata/style-library/prebuilt.json: the list in that archive, and a hash of the
// labels and colours of every style in the list. The test
// `styles_are_the_same_as_the_prebuilt_ones` compares what the server has at the
// same address. The other layers differ, because they depend on the tiles.
//
// `update-style-library.sh` runs this script with that archive.

import { execFileSync } from 'node:child_process';
import { readFileSync, writeFileSync } from 'node:fs';
import vm from 'node:vm';

const root = new URL('../', import.meta.url);
const read = (path) => readFileSync(new URL(path, root), 'utf8');

const context = vm.createContext({ URL });
vm.runInContext(read('versatiles/src/server/styles/library/versatiles-style.js'), context);

// FNV-1a, because it takes three lines here and in the test.
function hash(text) {
	let hash = 0xcbf29ce484222325n;
	for (const byte of Buffer.from(text)) hash = BigInt.asUintN(64, (hash ^ BigInt(byte)) * 0x100000001b3n);
	return hash.toString(16).padStart(16, '0');
}

const osm = JSON.parse(read('testdata/style-library/osm-tiles.json'));
const urls = { base: 'https://maps.example.org', osm };
const build = (builder, options) => {
	context.options = JSON.stringify(options);
	return hash(vm.runInContext(`JSON.stringify(VersaTilesStyle.${builder}(JSON.parse(options)))`, context));
};

const references = {};
for (const theme of vm.runInContext('VersaTilesStyle.osm.palettes', context)) {
	references[theme] = build('osm', { theme, text: { language: 'de' }, urls });
}
references.satellite = build('satellite', { osmOverlay: { text: { language: 'de' } }, urls });
writeFileSync(new URL('testdata/style-library/references.json', root), JSON.stringify(references, null, '\t') + '\n');

const archive = process.argv[2];
if (archive) {
	const extract = (name) =>
		JSON.parse(execFileSync('tar', ['-xzOf', archive, `${name}.json`], { maxBuffer: 2 ** 28 }).toString());
	const index = extract('index');
	const styles = {};
	for (const { id, languages = [], variants = [] } of index) {
		for (const file of ['style', ...languages, ...variants]) {
			const lines = extract(`${id}/${file}`)
				.layers.filter(({ type }) => type === 'background' || type === 'symbol')
				.map(({ id, layout, paint }) =>
					JSON.stringify([id, layout?.['text-field'], paint?.['text-color'], paint?.['background-color']]),
				);
			styles[`${id}/${file}`] = hash(lines.join('\n'));
		}
	}
	writeFileSync(
		new URL('testdata/style-library/prebuilt.json', root),
		JSON.stringify({ index, styles }, null, '\t') + '\n',
	);
}
