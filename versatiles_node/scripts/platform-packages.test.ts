import { readFileSync } from 'node:fs';
import { gzipSync } from 'node:zlib';
import {
	addPlatformPackages,
	comparePackages,
	type PackageJson,
	platformPackageNames,
	readFileFromTarball,
	readTarballPackage,
} from './platform-packages';

const pkg = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8')) as PackageJson;
const version = '1.2.3';
const names = platformPackageNames(pkg);

/** Writes a gzipped ustar archive, like `npm pack` does. */
function makeTarball(files: Record<string, string>): Buffer {
	const blocks: Buffer[] = [];
	for (const [path, content] of Object.entries(files)) {
		const data = Buffer.from(content, 'utf8');
		const header = Buffer.alloc(512);
		header.write(path, 0, 100, 'utf8');
		header.write('0000644\0', 100);
		header.write(data.length.toString(8).padStart(11, '0') + '\0', 124);
		header.write('0', 156);
		header.write('ustar\0' + '00', 257);
		blocks.push(header, data, Buffer.alloc((512 - (data.length % 512)) % 512));
	}
	blocks.push(Buffer.alloc(1024));
	return gzipSync(Buffer.concat(blocks));
}

describe('platformPackageNames', () => {
	test('names one package per napi target', () => {
		expect(names).toHaveLength(pkg.napi.targets.length);
		expect(names).toContain('@versatiles/versatiles-rs-darwin-arm64');
		expect(names).toContain('@versatiles/versatiles-rs-linux-x64-musl');
		expect(names).toContain('@versatiles/versatiles-rs-win32-x64-msvc');
	});
});

describe('comparePackages', () => {
	const all = names.map((name) => ({ name, version }));

	test('accepts every package at the version, in any order', () => {
		expect(comparePackages(names, version, [...all].reverse())).toEqual([]);
	});

	test('lists every problem', () => {
		const actual = [
			...all.slice(2),
			{ name: names[2], version },
			{ name: '@versatiles/versatiles-rs-freebsd-x64', version },
			{ name: names[3], version: '1.2.2' },
		];
		expect(comparePackages(names, version, actual)).toEqual([
			`${names[2]} is there more than once`,
			'@versatiles/versatiles-rs-freebsd-x64 is not a platform package of napi.targets',
			`${names[3]} is there more than once`,
			`${names[3]} has version 1.2.2, not 1.2.3`,
			`${names[0]} is missing`,
			`${names[1]} is missing`,
		]);
	});
});

describe('addPlatformPackages', () => {
	const tarballs = names.map((name) => ({ name, version }));

	test('pins every platform package to the version', () => {
		const updated = addPlatformPackages({ ...pkg, version }, version, tarballs);
		expect(updated.optionalDependencies).toEqual(Object.fromEntries(names.map((name) => [name, version])));
	});

	test('throws if a package is missing', () => {
		expect(() => addPlatformPackages({ ...pkg, version }, version, tarballs.slice(1))).toThrow(
			`${names[0]} is missing`,
		);
	});

	test('throws if package.json has another version', () => {
		expect(() => addPlatformPackages({ ...pkg, version: '1.2.2' }, version, tarballs)).toThrow(
			'package.json has version 1.2.2, not 1.2.3',
		);
	});
});

describe('readTarballPackage', () => {
	test('reads package/package.json and skips other entries', () => {
		const tgz = makeTarball({
			'package/README.md': 'x'.repeat(700),
			'package/package.json': JSON.stringify({ name: names[0], version, os: ['darwin'] }),
		});
		expect(readTarballPackage(tgz)).toEqual({ name: names[0], version });
	});

	test('throws without package/package.json', () => {
		const tgz = makeTarball({ 'package/index.js': '' });
		expect(readFileFromTarball(tgz, 'package/package.json')).toBeUndefined();
		expect(() => readTarballPackage(tgz)).toThrow('no package/package.json');
	});
});
