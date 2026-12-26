// Writes testdata/style-library/references.json: a hash of the styles that Node.js
// builds with our copy of @versatiles/style, for every theme and for the
// satellite map. The test `styles_are_the_same_as_in_node` builds them in the
// embedded engine and compares. `update-style-library.sh` runs this script.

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
