// What Rust calls. Text in, text out.
globalThis.versatilesBuildStyle = (builder, options) =>
	JSON.stringify(VersaTilesStyle[builder](JSON.parse(options)));
globalThis.versatilesThemes = () => JSON.stringify(VersaTilesStyle.osm.palettes);
