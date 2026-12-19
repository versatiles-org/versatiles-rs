/**
 * Lists, adds and checks the platform packages of the npm package: one per
 * target in `napi.targets`, each with the native binary for one platform.
 * The main package lists them as `optionalDependencies`, so npm installs the
 * one that matches the user's platform.
 *
 * The committed package.json doesn't list them. The release commit is made
 * before the release workflow publishes them, so npm couldn't add them to
 * package-lock.json, and the next `npm install` after the release changed the
 * lockfile. The release workflow adds them just before it publishes the main
 * package, as `napi prepublish` would.
 *
 * Run from `versatiles_node/`:
 *
 *     npx tsx scripts/platform-packages.ts list
 *     npx tsx scripts/platform-packages.ts add <version> <tarball-dir>
 *     npx tsx scripts/platform-packages.ts check <version>
 *
 * `list` prints the names. `add` checks that `<tarball-dir>` holds a tarball
 * of every platform package at `<version>`, and no other, and writes them into
 * package.json. `check` asks the npm registry for the `optionalDependencies` of
 * the main package at `<version>` and compares them with the names. `add` and `check` exit with an error that lists every
 * problem.
 */

import { execFileSync } from 'node:child_process';
import { readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { gunzipSync } from 'node:zlib';
import { parseTriple } from '@napi-rs/cli';

/** The parts of package.json this script reads or writes. */
export interface PackageJson {
	name: string;
	version: string;
	napi: { targets: string[] };
	optionalDependencies?: Record<string, string>;
}

/** The name and version of a package, as its package.json gives them. */
export interface PackageId {
	name: string;
	version: string;
}

/** The names of the platform packages, in the order of `napi.targets`. */
export function platformPackageNames(pkg: PackageJson): string[] {
	return pkg.napi.targets.map((target) => `${pkg.name}-${parseTriple(target).platformArchABI}`);
}

/**
 * Compares packages with the expected platform packages at `version`. Returns
 * one line per problem: a missing, unexpected or repeated package, or one with
 * another version. An empty list means they match.
 */
export function comparePackages(expected: string[], version: string, actual: PackageId[]): string[] {
	const problems: string[] = [];
	const seen = new Set<string>();
	for (const { name, version: actualVersion } of actual) {
		if (seen.has(name)) problems.push(`${name} is there more than once`);
		seen.add(name);
		if (!expected.includes(name)) problems.push(`${name} is not a platform package of napi.targets`);
		else if (actualVersion !== version) problems.push(`${name} has version ${actualVersion}, not ${version}`);
	}
	for (const name of expected) {
		if (!seen.has(name)) problems.push(`${name} is missing`);
	}
	return problems;
}

/**
 * Returns `pkg` with the platform packages added to its
 * `optionalDependencies`, pinned to `version`. Throws if `pkg` has another
 * version, or if `tarballs` aren't exactly the platform packages at `version`.
 */
export function addPlatformPackages(pkg: PackageJson, version: string, tarballs: PackageId[]): PackageJson {
	const names = platformPackageNames(pkg);
	const problems = comparePackages(names, version, tarballs);
	if (pkg.version !== version) problems.unshift(`package.json has version ${pkg.version}, not ${version}`);
	if (problems.length > 0) throw new Error(`The platform packages don't match:\n  ${problems.join('\n  ')}`);
	return {
		...pkg,
		optionalDependencies: {
			...pkg.optionalDependencies,
			...Object.fromEntries(names.map((name) => [name, version])),
		},
	};
}

/**
 * Returns the file at `path` in a gzipped tar archive, or `undefined` if it
 * has none. Reads the ustar format that `npm pack` writes and skips other
 * entries, such as pax headers.
 */
export function readFileFromTarball(tgz: Uint8Array, path: string): Buffer | undefined {
	const tar = gunzipSync(tgz);
	const text = (start: number, length: number) => {
		const field = tar.subarray(start, start + length);
		const end = field.indexOf(0);
		return field.subarray(0, end < 0 ? length : end).toString('utf8');
	};
	for (let offset = 0; offset + 512 <= tar.length;) {
		const name = text(offset, 100);
		if (name === '') break; // two empty blocks end the archive
		const prefix = text(offset + 345, 155);
		const size = parseInt(text(offset + 124, 12).trim() || '0', 8);
		const start = offset + 512;
		if ((prefix ? `${prefix}/${name}` : name) === path) return tar.subarray(start, start + size);
		offset = start + Math.ceil(size / 512) * 512;
	}
	return undefined;
}

/** Reads the name and version from the package.json in an npm tarball. */
export function readTarballPackage(tgz: Uint8Array): PackageId {
	const json = readFileFromTarball(tgz, 'package/package.json');
	if (!json) throw new Error('The tarball has no package/package.json');
	const { name, version } = JSON.parse(json.toString('utf8')) as PackageId;
	return { name, version };
}

function main(args: string[]): void {
	const pkg = JSON.parse(readFileSync('package.json', 'utf8')) as PackageJson;
	const [command, version, dir] = args;

	if (command === 'list' && args.length === 1) {
		console.log(platformPackageNames(pkg).join('\n'));
	} else if (command === 'add' && args.length === 3) {
		const files = readdirSync(dir, { recursive: true, encoding: 'utf8' }).filter((file) => file.endsWith('.tgz'));
		const tarballs = files.map((file) => readTarballPackage(readFileSync(join(dir, file))));
		const updated = addPlatformPackages(pkg, version, tarballs);
		writeFileSync('package.json', JSON.stringify(updated, null, 2) + '\n');
		console.log(`Added ${tarballs.length} platform packages at ${version} to package.json`);
	} else if (command === 'check' && args.length === 2) {
		const spec = `${pkg.name}@${version}`;
		const input = execFileSync('npm', ['view', spec, 'optionalDependencies', '--json'], {
			encoding: 'utf8',
			shell: process.platform === 'win32',
		}).trim();
		const dependencies = (input ? JSON.parse(input) : {}) as Record<string, string>;
		const published = Object.entries(dependencies).map(([name, v]) => ({ name, version: v }));
		const problems = comparePackages(platformPackageNames(pkg), version, published);
		if (problems.length > 0) {
			throw new Error(`The optionalDependencies of ${spec} on npm don't match:\n  ${problems.join('\n  ')}`);
		}
		console.log(`${spec} on npm lists all ${published.length} platform packages at ${version}`);
	} else {
		throw new Error('Usage: platform-packages.ts list | add <version> <tarball-dir> | check <version>');
	}
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
	try {
		main(process.argv.slice(2));
	} catch (error) {
		console.error(`❌ ${(error as Error).message}`);
		process.exit(1);
	}
}
