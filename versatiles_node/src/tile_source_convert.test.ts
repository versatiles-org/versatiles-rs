import { describe, it, expect, beforeEach, afterEach } from 'vitest';
import { TileSource } from '../index.js';
import { tmpdir } from 'os';
import path from 'path';
import fs from 'fs';

const TESTDATA_DIR = path.join(__dirname, '../../testdata');
const MBTILES_PATH = path.join(TESTDATA_DIR, 'berlin.mbtiles');

describe('TileSource.convertTo()', () => {
	let outputPath: string;

	beforeEach(() => {
		outputPath = path.join(tmpdir(), `test-convert-${Date.now()}.versatiles`);
	});

	afterEach(() => {
		if (fs.existsSync(outputPath)) {
			fs.unlinkSync(outputPath);
		}
	});

	it('should convert MBTiles to VersaTiles format', async () => {
		const source = await TileSource.fromPath(MBTILES_PATH);
		await source.convertTo(outputPath);

		expect(fs.existsSync(outputPath)).toBeTruthy();
		const stats = fs.statSync(outputPath);
		expect(stats.size).toBeGreaterThan(0);
	});

	describe('with a damaged tile', () => {
		let directory: string;
		let source: TileSource;

		beforeEach(async () => {
			directory = fs.mkdtempSync(path.join(tmpdir(), 'test-damaged-'));
			const tiles = path.join(directory, 'tiles');
			await (await TileSource.fromVpl('from_debug format=png | filter level_min=1 level_max=2')).convertTo(tiles);
			fs.writeFileSync(path.join(tiles, '2', '3', '3.png'), 'damaged');
			source = await TileSource.fromVpl(`from_container filename='${tiles}' | raster_flatten`);
		});

		afterEach(() => {
			fs.rmSync(directory, { recursive: true });
		});

		it('should fail instead of leaving the tile out', async () => {
			const messages: string[] = [];
			await expect(
				source.convertTo(outputPath, null, null, ({ type, message }) => {
					if (type === 'error') messages.push(message);
				}),
			).rejects.toThrow(/read error/);
			expect(fs.existsSync(outputPath)).toBe(false);
			expect(messages.join()).toMatch(/2\/3\/3/);
			fs.unlinkSync(outputPath.replace('.versatiles', '.incomplete.versatiles'));
		});

		it('should not fail because of an earlier error', async () => {
			await expect(source.getTile(2, 3, 3)).rejects.toThrow();
			await source.convertTo(outputPath, { maxZoom: 1 });
			expect(fs.existsSync(outputPath)).toBe(true);
		});
	});

	it('should convert with zoom filter options', async () => {
		const source = await TileSource.fromPath(MBTILES_PATH);
		await source.convertTo(outputPath, {
			minZoom: 5,
			maxZoom: 10,
			compress: 'gzip',
		});

		expect(fs.existsSync(outputPath)).toBeTruthy();
	});

	it('should convert with bbox filter', async () => {
		const source = await TileSource.fromPath(MBTILES_PATH);
		await source.convertTo(outputPath, {
			bbox: [13.0, 52.0, 14.0, 53.0], // Berlin area
			bboxBorder: 1,
		});

		expect(fs.existsSync(outputPath)).toBeTruthy();
	});

	it('should receive progress updates', async () => {
		const source = await TileSource.fromPath(MBTILES_PATH);
		const progressUpdates: number[] = [];

		await source.convertTo(
			outputPath,
			null,
			(progress) => {
				progressUpdates.push(progress.percentage);
			},
			null,
		);

		expect(progressUpdates.length).toBeGreaterThan(0);
		expect(progressUpdates[progressUpdates.length - 1]).toBeCloseTo(100, 0);
	});

	it('should receive message updates', async () => {
		const source = await TileSource.fromPath(MBTILES_PATH);
		const messages: Array<{ type: string; message: string }> = [];

		await source.convertTo(outputPath, null, null, (data) => {
			messages.push(data);
		});

		expect(messages.length).toBeGreaterThan(0);
		// Messages can be 'step', 'warning', or 'error'
		const validTypes = messages.every((m) => ['step', 'warning', 'error'].includes(m.type));
		expect(validTypes).toBeTruthy();
	});

	it('should convert VPL sources successfully', async () => {
		const vpl = 'from_container filename="berlin.mbtiles" | filter level_min=5 level_max=10';
		const source = await TileSource.fromVpl(vpl, TESTDATA_DIR);

		await source.convertTo(outputPath);

		expect(fs.existsSync(outputPath)).toBeTruthy();
		const stats = fs.statSync(outputPath);
		expect(stats.size).toBeGreaterThan(0);
	});
});
