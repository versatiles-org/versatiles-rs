# VersaTiles Pipeline

VersaTiles Pipeline is a robust toolkit designed for efficiently generating and processing large volumes of tiles. It uses multithreading to stream, process, and transform tiles from one or more sources in parallel, either for storing them in a new tile container or delivering them in real-time through a server:

```bash
# save the processed tiles in a container:
versatiles convert pipeline.vpl result.versatiles

# serve the tiles directly via the server:
versatiles serve pipeline.vpl
```

## Operations

**Read:** [`from_color`](#from_color) · [`from_container`](#from_container) · [`from_csv`](#from_csv) · [`from_debug`](#from_debug) · [`from_gdal_dem`](#from_gdal_dem) · [`from_gdal_raster`](#from_gdal_raster) · [`from_geo`](#from_geo) · [`from_grid`](#from_grid) · [`from_h3`](#from_h3) · [`from_merged_vector`](#from_merged_vector) · [`from_planet`](#from_planet) · [`from_stacked`](#from_stacked) · [`from_stacked_raster`](#from_stacked_raster) · [`from_tile`](#from_tile) · [`from_tilejson`](#from_tilejson)

**Transform:** [`dem_colorize`](#dem_colorize) · [`dem_contour`](#dem_contour) · [`dem_hillshade`](#dem_hillshade) · [`dem_overscale`](#dem_overscale) · [`dem_overview`](#dem_overview) · [`dem_quantize`](#dem_quantize) · [`dem_slope`](#dem_slope) · [`dem_tile_resize`](#dem_tile_resize) · [`filter`](#filter) · [`meta_update`](#meta_update) · [`raster_flatten`](#raster_flatten) · [`raster_format`](#raster_format) · [`raster_levels`](#raster_levels) · [`raster_mask`](#raster_mask) · [`raster_overscale`](#raster_overscale) · [`raster_overview`](#raster_overview) · [`raster_tile_resize`](#raster_tile_resize) · [`remap_coords`](#remap_coords) · [`vector_branch`](#vector_branch) · [`vector_filter_features`](#vector_filter_features) · [`vector_filter_layers`](#vector_filter_layers) · [`vector_filter_properties`](#vector_filter_properties) · [`vector_mask`](#vector_mask) · [`vector_overzoom`](#vector_overzoom) · [`vector_reduce_to_style`](#vector_reduce_to_style) · [`vector_rename_layer`](#vector_rename_layer) · [`vector_repair`](#vector_repair) · [`vector_update_properties`](#vector_update_properties)

## Defining a pipeline

To define a pipeline, create a `.vpl` file and describe the pipeline using the **VersaTiles Pipeline Language (VPL)**. Pipelines always begin with a read operation (name starts with `from_`), optionally followed by one or more transform operations, separated by the pipe symbol (`|`).

Example:

```vpl
from_container filename="world.versatiles" | do_some_filtering | do_some_processing
```

A pipeline can also be passed inline on the command line — and written to a local or remote target, or served live — without a `.vpl` file. See [Usage in the main README](https://github.com/versatiles-org/versatiles-rs#usage) and `versatiles help source` for CLI invocation and data-source syntax.

### Reading raw vector data

A pipeline does not have to start from an existing tile container: `from_geo` reads GeoJSON, line-delimited GeoJSON and Shapefiles, and `from_csv` reads tabular point data, both emitting MVT tiles on demand.

```vpl
from_geo filename="places.geojson" layer_name="places" max_zoom=12
```

### Generating grid cells

Gridded statistics — population per cell, sensor readings, anything aggregated to a regular tessellation — are published as tables keyed on a cell id, without the geometry that id refers to. `from_grid` and `from_h3` generate that geometry, so the table can be joined onto it with `vector_update_properties`:

```vpl
from_grid epsg=3035 size=1000 bbox=[5.8,47.2,15.1,55.1]
  | vector_update_properties data_source_path="population.csv"
      layer_name="grid" id_field_tiles="id" id_field_data="GRD_ID"
```

`from_grid` produces squares of a fixed size in a projected CRS, `from_h3` produces H3 hexagons addressed by resolution. See their own sections for ids, projections and the zoom level each starts at.

## Operation Format

Each operation follows this structure:

```vpl
operation_name parameter1="value1" parameter2="value2" ...
```

For read operations that combine multiple sources, use a comma-separated list within square brackets:

Example:

```vpl
from_stacked [
   from_container filename="world.versatiles",
   from_container filename="europe.versatiles" | filter level_min=5,
   from_container filename="germany.versatiles"
]
```

### Parameter values

A value can be written in three ways:

- **bare** — letters, digits and `.`, `-`, `_`, e.g. `level_min=5`, `format=webp`, `nodata=-0.5`. Anything else (spaces, `=`, `|`, `[`, `]`, `,`, quotes) has to be quoted.
- **single-quoted** — `'…'` is taken literally up to the next `'`. There are no escapes, so a single-quoted value cannot itself contain `'`.
- **double-quoted** — `"…"` supports the escapes `\\`, `\"`, `\n` and `\t`. Use this form for a value containing a single quote, e.g. `expr="name == 'Berlin'"`.

Both quoted forms may be empty: `""` and `''` are the empty string. That is distinct from omitting the parameter — an absent parameter falls back to its default, whereas an empty one is a value that the operation receives and validates like any other, so operations expecting a number or a filename will reject it.

To pass several values to one parameter, use a comma-separated list in square brackets, e.g. `layer=["place", "water"]`. The same three forms apply to each element.

### Files and URLs

Every parameter that takes a file path resolves a relative one against the `.vpl` file's own directory, so a pipeline and the data it reads can be moved together. The individual parameters below do not repeat this.

A parameter documented as "path or URL" also takes an `http`, `https` or `sftp` URL (`sftp` where the build includes it). The file is fetched once, whole, when the pipeline is built:

```vpl
from_geo filename="https://example.org/data/places.geojson"
  | vector_reduce_to_style style="https://example.org/styles/basic.json"
```

- A remote file is held in memory while it is read. An `http` or `https` response over 256 MB is refused; raise the limit with the environment variable `VERSATILES_MAX_HTTP_BODY_BYTES`. A large local file is still read from disk piece by piece.
- Where the format comes from the extension (`from_geo`, `from_tile`), it is taken from the URL's last path segment: `…/places.geojson?key=abc` works, `…/items?f=geojson` does not. A Shapefile has to be local, because its `.dbf` and `.prj` lie beside it.
- A password in a URL is used, and left out of every message.
- The same pipeline gives a different result when the file behind a URL changes. For a result you can reproduce, use a URL that names a version.

A `.vpl` file that is itself opened from a URL resolves every path against its own URL, the way a web page resolves its links: `style.json` is read from beside it and `/data/x.csv` from the root of its server. Such a pipeline cannot read a file on the machine that runs it, so a parameter that needs a local file — a GDAL input, a `cutline`, an `ssh_identity`, a Shapefile — cannot be used in it. A query string in the `.vpl` file's URL is not carried over to the files it names, so a presigned URL does not extend to them: each needs its own.

---

# READ operations

---

## from_color

Generates raster tiles of a single solid colour.

### Parameters

- _`color`: RRGGBB | [r,g,b] (optional)_ - Hex colour, `RRGGBB` or `RRGGBBAA`. Defaults to `000000`.
- _`tile_size`: TileSize (optional)_ - Values: `256`, `512`. Tile size in pixels. Defaults to `512`.
- _`format`: RasterTileFormat (optional)_ - Values: `avif`, `jpg`, `png`, `webp`. Format to encode the tiles in. Defaults to `png`.

---

## from_container

Reads a tile container, such as a `*.versatiles`, `*.mbtiles`, `*.pmtiles` or `*.tar` file.

`filename` takes a local path or a URL — `filename="world.versatiles"` as readily as `filename="https://example.com/world.versatiles"`. Run `versatiles help source` for the URL and authentication syntax.

`ssh_identity` names a key for this source alone, overriding `--ssh-identity` and `VERSATILES_SSH_IDENTITY`, so one pipeline can read from two SFTP hosts that need different keys. It is ignored for every other scheme, and naming a key ties the `.vpl` file to machines that have it.

### Parameters

- **`filename`: path or URL (required)** - Path to the container, or an `http`, `https` or `sftp` URL.
- _`ssh_identity`: path (optional)_ - Private key for this one `sftp://` source. Defaults to the global setting.

---

## from_csv

Reads a CSV file with longitude and latitude columns and emits MVT point tiles.

Left to itself, `max_zoom` picks the level at which the median feature spans roughly 4 tile-pixels, capped at 14. Points count as size zero, so a CSV of points always lands on the cap.

Cells that look like numbers or booleans become numbers or booleans, so a filter such as `population > 2000000` works. A number with a leading zero, such as the postcode `01067`, stays text, and `string_columns` keeps a whole column as text. With a `decimal_separator`, only cells that are numbers change, and it applies to `lon_column` and `lat_column` as well.

`properties_include` and `properties_exclude` act on what is left after the coordinate and id columns are consumed, so naming `lon_column`, `lat_column` or `id_column` in either has no effect.

A tile over `max_tile_bytes` is dropped while streaming and an error when a single tile is requested. Raise the cap when a legitimate low-zoom tile exceeds it, or set `max_tile_bytes=none` to emit tiles at any size; the soft-cap warning threshold, 200 KB at the default, scales with it.

`bbox` is `[west, south, east, north]` in degrees, and crops while reading: rows outside it are dropped before anything is built, and the tile pyramid is clipped to it. That turns a large CSV into one region's tiles in a single pass, where cropping afterwards with `versatiles convert --bbox` means writing the whole thing out first. The crop is tile-granular, as it is there.

### Parameters

- **`filename`: path or URL (required)** - Path or URL of the CSV file.
- **`lon_column`: String (required)** - Column holding the longitude, in WGS84 degrees.
- **`lat_column`: String (required)** - Column holding the latitude, in WGS84 degrees.
- _`id_column`: String (optional)_ - Column to expose as the feature id. Defaults to emitting no id.
- _`delimiter`: ASCII char (optional)_ - Character separating a row's fields. Defaults to `,`.
- _`decimal_separator`: char (optional)_ - Decimal separator for parsing numbers, so `,` reads `1.234,56` as 1234.56. Defaults to `.`.
- _`string_columns`: [String,...] (optional)_ - Columns to keep as text though they look like numbers, such as postcodes. Defaults to none.
- _`has_header`: bool (optional)_ - Whether the first row holds column names; `false` is not supported yet. Defaults to `true`.
- _`layer_name`: String (optional)_ - Name of the layer to write into. Defaults to the file's stem.
- _`min_zoom`: 0-30 (optional)_ - Lowest zoom level to emit. Defaults to `0`.
- _`max_zoom`: 0-30 (optional)_ - Highest zoom level to emit. Defaults to a heuristic capped at `14`.
- _`bbox`: [west,south,east,north] (optional)_ - Area to restrict the output to, in WGS84 degrees. Defaults to the input's extent.
- _`properties_include`: [String,...] (optional)_ - Columns to keep as properties. Mutually exclusive with `properties_exclude`. Defaults to all.
- _`properties_exclude`: [String,...] (optional)_ - Columns to drop. Mutually exclusive with `properties_include`. Defaults to none.
- _`point_reduction`: PointReductionStrategy (optional)_ - Values: `none`, `drop_rate`, `min_distance`. How to thin out points too close to distinguish. Defaults to `min_distance`.
- _`point_reduction_value`: f32 (optional)_ - Distance in tile-pixels for `min_distance`, keep-fraction for `drop_rate`. Defaults to `16`/`0.5`.
- _`compression`: TileCompression (optional)_ - Values: `none`, `gzip`, `brotli`, `zstd`. Compression applied before the tiles leave. Defaults to `gzip`.
- _`max_tile_bytes`: u32 | none (optional)_ - Size in bytes above which a tile counts as broken. Defaults to `1048576`.

---

## from_debug

Generates tiles that draw their own coordinates, for inspecting a pipeline.

### Parameters

- _`format`: DebugTileFormat (optional)_ - Values: `mvt`, `avif`, `jpg`, `png`, `webp`. Format to generate the tiles in. Defaults to `mvt`.

---

## from_gdal_dem

Reads a GDAL elevation dataset and encodes it as terrain RGB tiles.

### Zoom levels

Unless `level_min` is set, this emits a single zoom level: the dataset's native one. Follow it with [`dem_overview`](#dem_overview) to build the levels below:

```vpl
from_gdal_dem filename="elevation.tif" | dem_overview
```

That is far cheaper than lowering `level_min`. GDAL reads the source at full resolution for every tile it renders, so a low-zoom tile costs as much as all the data it covers, while `dem_overview` builds each tile from the four above it. Use `dem_overview` rather than `raster_overview`, which averages the encoded channels separately and corrupts the elevations.

### Where there is no data

Outside the dataset, outside the cutline and wherever the dataset has its `nodata` value, there is no height, and those pixels are transparent. Their colour is that of 0 m, for readers that ignore alpha. A tile without any data is left out, and a tile the data covers completely has no alpha channel at all.

### Placing an unreferenced raster

A scanned map or a plain image export carries no georeferencing, and GDAL cannot place it at all. `crs` supplies the coordinate system and one of `bounds` or `geo_transform` supplies the position; `crs` on its own is not enough, because a coordinate system says nothing about where the pixels sit.

`bounds` is the north-up shorthand: `west,south,east,north` in the units of `crs` — metres for a projected system, degrees for `4326`. Pixel size is derived from the raster's own dimensions, exactly as `gdal_translate -a_ullr` does, so it cannot disagree with the image.

`geo_transform` takes the six GDAL coefficients verbatim, which is what a rotated or skewed raster needs:

```text
origin_x, pixel_width, row_rotation, origin_y, column_rotation, pixel_height
```

`origin_y` is the fourth number rather than the second, and `pixel_height` is normally negative. `gdalinfo -json` prints this array as its `geoTransform` field, which is the safest thing to copy. World files (`.tfw`, `.wld`) hold the same six values in a different order and measure the origin from the pixel centre rather than its corner, so their numbers cannot be pasted in unchanged.

The two are mutually exclusive, and neither writes anything to the file on disk.

### Parameters

- **`filename`: path (required)** - Path to the DEM dataset.
- _`encoding`: DemEncoding (optional)_ - Values: `mapbox`, `terrarium`. How elevation is packed into the RGB channels. Defaults to `mapbox`.
- _`tile_size`: TileSize (optional)_ - Values: `256`, `512`. Tile size in pixels. Defaults to `512`.
- _`level_max`: 0-30 (optional)_ - Highest zoom level to generate. Defaults to the dataset's native resolution.
- _`level_min`: 0-30 (optional)_ - Lowest zoom level to generate. Defaults to `level_max`.
- _`gdal_reuse_limit`: u32 (optional)_ - How many tiles a GDAL instance renders before being replaced. Defaults to `100`.
- _`gdal_concurrency_limit`: u8 (optional)_ - How many GDAL instances may run at once. Defaults to `4`.
- _`cutline`: path (optional)_ - GeoJSON polygon outside which pixels become nodata. Defaults to the whole dataset.
- _`crs`: EPSG code (optional)_ - EPSG code to read the dataset with. Defaults to the dataset's own.
- _`bounds`: west,south,east,north (optional)_ - Extent as `west,south,east,north` in the units of `crs`. Defaults to the dataset's own.
- _`geo_transform`: 6 coefficients (optional)_ - The six GDAL geotransform coefficients. Defaults to the dataset's own.

---

## from_gdal_raster

Reads a GDAL raster dataset and reprojects it into tiles.

When building a virtual raster with `gdalbuildvrt`, pass `-addalpha` — without it the VRT carries no alpha channel and nothing outside the data becomes transparent.

### Zoom levels

Unless `level_min` is set, this emits a single zoom level: the dataset's native one. Follow it with [`raster_overview`](#raster_overview) to build the levels below:

```vpl
from_gdal_raster filename="orthophoto.tif" | raster_overview
```

That is far cheaper than lowering `level_min`. GDAL reads the source at full resolution for every tile it renders, so a low-zoom tile costs as much as all the data it covers, while `raster_overview` builds each tile from the four above it.

### Accuracy

Many older national coordinate systems, such as the British National Grid, need a grid file for an accurate conversion. Without it, the tiles can be off by some metres. GDAL packages often lack these files, so for European systems, VersaTiles downloads the missing one from `cdn.proj.org` once and keeps it in PROJ's user folder. Elsewhere, or if that fails, a warning names the file. `PROJ_NETWORK=OFF` turns the downloads off.

### ECW images

GDAL itself reads ECW only with a proprietary SDK, so VersaTiles decodes version 2 of the format on its own. For version 3, GDAL still needs the SDK. Many ECW files name their projection without an EPSG code; these need `crs`, while the position comes from the file:

```vpl
from_gdal_raster filename="lyon.ecw" crs=3946 | raster_overview
```

Unless `bands` is set, the first three bands are used as red, green and blue. A fourth is usually near infrared, which `bands="4,1,2"` shows as red. If a fifth band is a mask for areas without data, these become transparent.

### Placing an unreferenced raster

A scanned map or a plain image export carries no georeferencing, and GDAL cannot place it at all. `crs` supplies the coordinate system and one of `bounds` or `geo_transform` supplies the position; `crs` on its own is not enough, because a coordinate system says nothing about where the pixels sit.

`bounds` is the north-up shorthand: `west,south,east,north` in the units of `crs` — metres for a projected system, degrees for `4326`. Pixel size is derived from the raster's own dimensions, exactly as `gdal_translate -a_ullr` does, so it cannot disagree with the image.

`geo_transform` takes the six GDAL coefficients verbatim, which is what a rotated or skewed raster needs:

```text
origin_x, pixel_width, row_rotation, origin_y, column_rotation, pixel_height
```

`origin_y` is the fourth number rather than the second, and `pixel_height` is normally negative. `gdalinfo -json` prints this array as its `geoTransform` field, which is the safest thing to copy. World files (`.tfw`, `.wld`) hold the same six values in a different order and measure the origin from the pixel centre rather than its corner, so their numbers cannot be pasted in unchanged.

The two are mutually exclusive, and neither writes anything to the file on disk.

### Parameters

- **`filename`: path (required)** - Path to the raster dataset.
- _`tile_size`: TileSize (optional)_ - Values: `256`, `512`. Tile size in pixels. Defaults to `512`.
- _`level_max`: 0-30 (optional)_ - Highest zoom level to generate. Defaults to the dataset's native resolution.
- _`level_min`: 0-30 (optional)_ - Lowest zoom level to generate. Defaults to `level_max`.
- _`gdal_reuse_limit`: u32 (optional)_ - How many tiles a GDAL instance renders before being replaced. Defaults to `100`.
- _`gdal_concurrency_limit`: u8 (optional)_ - How many GDAL instances may run at once. Defaults to `4`.
- _`tile_format`: RasterTileFormat (optional)_ - Values: `avif`, `jpg`, `png`, `webp`. Format to encode the tiles in. Defaults to `png`.
- _`cutline`: path (optional)_ - GeoJSON polygon outside which pixels become transparent. Defaults to the whole dataset.
- _`bands`: band indices (optional)_ - Band indices to read as colour channels, 1-based. Defaults to the colour interpretation.
- _`nodata`: nodata values (optional)_ - Pixel values to render as transparent. Defaults to the dataset's own.
- _`crs`: EPSG code (optional)_ - EPSG code to read the dataset with. Defaults to the dataset's own.
- _`bounds`: west,south,east,north (optional)_ - Extent as `west,south,east,north` in the units of `crs`. Defaults to the dataset's own.
- _`geo_transform`: 6 coefficients (optional)_ - The six GDAL geotransform coefficients. Defaults to the dataset's own.

---

## from_geo

Reads a GeoJSON or Shapefile and emits MVT vector tiles.

The input format is detected from the file extension:

| Extension                                           | Format                                             |
| --------------------------------------------------- | -------------------------------------------------- |
| `.geojson`, `.json`                                 | GeoJSON `FeatureCollection`, `Feature` or geometry |
| `.ndjson`, `.geojsonl`, `.ndgeojson`, `.geojsonseq` | line-delimited GeoJSON, one feature per line       |
| `.shp`                                              | Esri Shapefile                                     |

A `.geojsonseq` file may prefix each record with the RFC 8142 record separator `U+001E`. GeoJSON features whose `geometry` is `null` have no location and are skipped with a warning. A property that holds an array or an object becomes a string with its JSON, such as `["a","b"]`, because vector tiles can't store either.

Input must be **EPSG:4326 lon/lat in degrees, longitude first** — reprojection is not performed. Coordinates outside that range are refused, as is a GeoJSON `crs` member naming another projection, but lat/lon input with the axes swapped is in range and cannot be detected: it produces valid tiles of the wrong place. Reproject first if needed, e.g. `ogr2ogr -t_srs EPSG:4326 out.geojson in.geojson`. A shapefile without a `.prj` is read as WGS84 with a warning, since it carries no CRS of its own.

Left to itself, `max_zoom` picks the level at which the median feature spans roughly 4 tile-pixels, capped at 14. Points count as size zero, so a mostly-point dataset lands on the cap.

A tile over `max_tile_bytes` is dropped while streaming and an error when a single tile is requested. Raise the cap when a legitimate low-zoom tile exceeds it, or set `max_tile_bytes=none` to emit tiles at any size; the soft-cap warning threshold, 200 KB at the default, scales with it.

`bbox` is `[west, south, east, north]` in degrees, and crops while reading: features outside it are dropped before anything is built, and the tile pyramid is clipped to it. That turns a planet-scale extract into one city's tiles in a single pass, where cropping afterwards with `versatiles convert --bbox` means writing the whole thing out first. The crop is tile-granular, as it is there — a boundary tile keeps whatever falls inside it, including the parts of a feature that reach past the box.

`ignore_id` exists because MVT requires a `uint64` feature id. A string id — as USGS earthquake data has — is dropped at encode time anyway, so setting this makes that explicit; it is also the way to discard an id that is just noise.

### Parameters

- **`filename`: path or URL (required)** - Path or URL of the input file; its format comes from the extension.
- _`layer_name`: String (optional)_ - Name of the layer to write into. Defaults to the file's stem.
- _`min_zoom`: 0-30 (optional)_ - Lowest zoom level to emit. Defaults to `0`.
- _`max_zoom`: 0-30 (optional)_ - Highest zoom level to emit. Defaults to a heuristic capped at `14`.
- _`bbox`: [west,south,east,north] (optional)_ - Area to restrict the output to, in WGS84 degrees. Defaults to the input's extent.
- _`properties_include`: [String,...] (optional)_ - Properties to keep. Mutually exclusive with `properties_exclude`. Defaults to all.
- _`properties_exclude`: [String,...] (optional)_ - Properties to drop. Mutually exclusive with `properties_include`. Defaults to none.
- _`polygon_min_area`: f32 (optional)_ - Area in square tile-pixels below which a polygon is dropped. Defaults to `4`.
- _`polygon_simplify`: f32 (optional)_ - Douglas-Peucker tolerance for polygons, in tile-pixels. Defaults to `4`.
- _`line_min_length`: f32 (optional)_ - Length in tile-pixels below which a line is dropped. Defaults to `4`.
- _`line_simplify`: f32 (optional)_ - Douglas-Peucker tolerance for lines, in tile-pixels. Defaults to `4`.
- _`point_reduction`: PointReductionStrategy (optional)_ - Values: `none`, `drop_rate`, `min_distance`. How to thin out points too close to distinguish. Defaults to `min_distance`.
- _`point_reduction_value`: f32 (optional)_ - Distance in tile-pixels for `min_distance`, keep-fraction for `drop_rate`. Defaults to `16`/`0.5`.
- _`compression`: TileCompression (optional)_ - Values: `none`, `gzip`, `brotli`, `zstd`. Compression applied before the tiles leave. Defaults to `gzip`.
- _`max_tile_bytes`: u32 | none (optional)_ - Size in bytes above which a tile counts as broken. Defaults to `1048576`.
- _`ignore_id`: bool (optional)_ - Whether to drop each feature's `id` before encoding. Defaults to `false`.

---

## from_grid

Generates vector tiles holding the cells of a projected square grid.

Gridded statistics are published as a table keyed on a cell id, without the geometry that id refers to. This generates that geometry, so the table can be joined onto it with `vector_update_properties`.

Without GDAL, `epsg` accepts `3035` (ETRS89-LAEA, what European gridded statistics use), `3857` (web mercator) and `4326` (WGS84 lon/lat). A build with the `gdal` feature accepts any code, at roughly ten times the cost per coordinate — and released binaries ship without GDAL, so a `.vpl` naming another code will not run on one.

`bbox` is required: a grid of squares has no extent beyond the one it is given, and in a projected CRS an extent outside the projection's own area is not so much wrong as meaningless.

Within that bbox the grid covers every zoom from the level its cells become legible at up to level 30. Nothing is generated until a tile is asked for, so bound the work where it is done: `versatiles convert --max-zoom`, or a `filter` operation.

`id_template` builds the cell id from literal text and placeholders: `{x}` and `{y}` for the corner, `{epsg}` and `{size}` for the grid's own arguments, each taking an optional divisor (`{x/1000}`), a sign style and a zero-padded width (`{x/100:h04}`). The sign style is `-` for a minus sign when negative (the default), `+` for one either way, `h` for a hemisphere letter — N/S for `y`, E/W for `x` — before the digits, and `H` for one after them.

| Published as                                             | `id_template`                       |
| -------------------------------------------------------- | ----------------------------------- |
| `CRS3035RES1000mN2691000E4341000` (INSPIRE, the default) | `CRS{epsg}RES{size}m{y:h}{x:h}`     |
| `1kmN2689E4337` (GEOSTAT short form)                     | `{size/1000}km{y/1000:h}{x/1000:h}` |
| `E0643N4567` (CBS Netherlands)                           | `{x/100:h04}{y/100:h04}`            |
| `250mN674400E31725` (Statistics Finland)                 | `{size}m{y/10:h}{x/10:h}`           |

Cell size is fixed by `size` and does not change with zoom — that is what keeps an id stable enough to join against — so low zoom levels are unusable, and the pyramid starts at the level where a tile holds at most `max_cells_per_tile` cells.

A cell reaching into several tiles is drawn in each of them, clipped to the tile it is in. The same id therefore recurs across tiles, which is what a join expects — but the geometry carrying it in any one tile is only the part inside that tile, so it is not something to measure areas from.

### Parameters

- **`epsg`: EPSG code (required)** - EPSG code of the grid's coordinate reference system.
- **`size`: f64 (required)** - Edge length of a cell, in the CRS's units — meters, or degrees for `epsg=4326`.
- **`bbox`: [west,south,east,north] (required)** - Area to cover, in WGS84 degrees.
- _`offset`: [f64,f64] (optional)_ - Lower-left corner of cell `(0, 0)`, in CRS units. Defaults to `[0,0]`.
- _`max_cells_per_tile`: u32 (optional)_ - Roughly how many cells one tile may hold. Defaults to `1024`.
- _`id_template`: String (optional)_ - Cell id format. Defaults to `CRS{epsg}RES{size}m{y:h}{x:h}`.
- _`id_field`: String (optional)_ - Property holding the cell id. Defaults to `id`.
- _`x_field`: String (optional)_ - Property holding the corner's easting. Defaults to `x`.
- _`y_field`: String (optional)_ - Property holding the corner's northing. Defaults to `y`.
- _`densify_tolerance`: f64 (optional)_ - How far a cell edge may stray from its true curve, in tile pixels. Defaults to `0.5`.
- _`layer_name`: String (optional)_ - Name of the layer to write into. Defaults to `grid`.

---

## from_h3

Generates vector tiles holding H3 hexagons.

The hexagonal counterpart to `from_grid`: data published as a table keyed on an H3 index gets the geometry that index refers to, ready to be joined onto with `vector_update_properties`.

Resolution `0` gives cells of about 4,250,000 km² and `15` about 0.9 m²; `resolution=8` lands near 0.7 km². The full table of cell areas and edge lengths is at <https://h3geo.org/docs/core-library/restable/>.

The source covers the whole planet, from the zoom its cells become legible at up to level 30. Nothing is generated until a tile is asked for, so bound the work where it is done instead: `versatiles convert --bbox --max-zoom`, or a `filter` operation.

Cell size is fixed by the resolution and does not change with zoom — that is what keeps an id stable enough to join against — so low zoom levels are unusable, and the pyramid starts at the level where a tile holds at most `max_cells_per_tile` cells. Cells are measured at the equator, where mercator stretches them least, so the level it starts at holds everywhere.

A cell reaching into several tiles is drawn in each of them, clipped to the tile it is in. The same id therefore recurs across tiles, which is what a join expects — but the geometry carrying it in any one tile is only the part inside that tile, so it is not something to measure areas from.

### Parameters

- **`resolution`: 0-15 (required)** - H3 resolution, `0` is coarsest and `15` finest.
- _`max_cells_per_tile`: u32 (optional)_ - Roughly how many cells one tile may hold. Defaults to `1024`.
- _`layer_name`: String (optional)_ - Name of the layer to write into. Defaults to `grid`.
- _`id_field`: String (optional)_ - Property holding the H3 index. Defaults to `h3`.

---

## from_merged_vector

Merges several vector tile sources into one, keeping every feature.

Each output tile carries the features and properties of all the sources at that coordinate, so layers with the same name end up side by side rather than one replacing the other.

Put the base map first. The result keeps its tile schema, such as `shortbread@1.1`, when features like contour lines are merged into it.

### Sources

The sources to merge, all of which must provide vector tiles.

---

## from_planet

Generates satellite-like or elevation tiles of an invented, Earth-sized planet.

The planet has continents, a sea floor, mountain ranges and hills, computed from fractal noise when a tile is requested. It needs no data and covers the whole world at every zoom level. The same `seed` always gives the same planet within a version of VersaTiles; a new version may change it.

By default, the tiles show the planet from above, sunlit from the north-west. Its colours follow from a climate: it is colder towards the poles and higher up, wet at the equator, dry around 30°, inside of continents and behind mountains. Temperature and moisture decide what grows, from tundra and taiga over savanna and dunes to rainforest. Where it is steep or bare, the rock shows, such as red sandstone or dark basalt. Coasts are cliffs where the rock is hard and faces the wind, and beaches where it is soft or sheltered.

```vpl
from_planet seed=60
```

With `output=dem`, they contain the heights of the same planet, for terrain or for the `dem_*` operations:

```vpl
from_planet seed=60 output=dem | dem_hillshade ramp=default
```

Every zoom level can be generated, so set the highest one when converting to a file, for example with `filter level_max=6`.

Set `rivers=true` to add rivers and lakes, with their valleys, to both outputs:

```vpl
from_planet seed=60 rivers=true
```

A river depends on all the land upstream, so the water of the whole planet is computed once at startup. That takes about 35 seconds of processor time, spread over all cores, and up to 400 MB of memory for each `seed`. Operations with the same `seed` share the result.

Set it for all outputs of a planet or for none, or the heights will not match the colours.

To test a server or a frontend, `fast=true` draws a sketch of the same planet several times as fast. It has fewer details and no single trees, and its heights differ a little.

```vpl
from_planet fast=true
```

### Parameters

- _`seed`: u32 (optional)_ - Number that selects the planet. Defaults to `60`.
- _`output`: PlanetOutput (optional)_ - Values: `dem`, `rgb`. What the tiles show, colours or heights. Defaults to `rgb`.
- _`encoding`: DemEncoding (optional)_ - Values: `mapbox`, `terrarium`. How elevation is packed into the RGB channels, for `output=dem`. Defaults to `mapbox`.
- _`tile_size`: TileSize (optional)_ - Values: `256`, `512`. Tile size in pixels. Defaults to `512`.
- _`rivers`: bool (optional)_ - Adds rivers and lakes, which costs time at startup and memory. Defaults to `false`.
- _`fast`: bool (optional)_ - Draws a simpler planet several times as fast, for tests. Defaults to `false`.

---

## from_stacked

Overlays several tile sources, taking each tile from the first source that has it.

### Sources

The sources to stack, in priority order, all with the same format.

---

## from_stacked_raster

Blends several raster tile sources into one by alpha-compositing them.

Unlike `from_stacked`, which picks one source's tile whole, this composites them pixel by pixel, so a translucent source lets the ones beneath it show through.

With `auto_overscale=true`, a request that no source covers natively returns an empty stream rather than a blank tile. Put a `raster_overscale` _after_ `from_stacked_raster` to fill those in — upscaling one blended tile is cheaper than upscaling each source separately. It fills them up to the highest level any of the sources has, from the nearest level below that has a blended tile.

Elevation sources (tile schema `dem/…`) can be stacked with each other if they all have the same schema; the result keeps it, and is encoded without loss. They cannot be stacked with images, or written as `jpg` or `avif`.

### Sources

The sources to blend, with the first on top. All must provide raster tiles at the same resolution.

### Parameters

- _`format`: RasterTileFormat (optional)_ - Values: `avif`, `jpg`, `png`, `webp`. Format to encode the blended tiles in. Defaults to the first source's.
- _`auto_overscale`: bool (optional)_ - Whether to wrap each source in `raster_overscale`. Defaults to `false`.

---

## from_tile

Reads one tile file and returns it for every requested coordinate.

### Parameters

- **`filename`: path or URL (required)** - Path or URL of the tile file; its format comes from the extension.

---

## from_tilejson

Reads tiles from a remote tile server described by a TileJSON endpoint.

The TileJSON document is fetched once when the pipeline is built, and each tile is then requested individually through the URL template in its `tiles` array. A relative template is resolved against the TileJSON's own URL.

A URL that points at something other than a TileJSON, such as a tile container, is refused after its first bytes, with what it appears to be; a container is read with `from_container`.

### Parameters

- **`url`: URL (required)** - URL of the TileJSON endpoint.
- _`max_retries`: u16 (optional)_ - How often to retry a failed tile request. Defaults to `3`.
- _`max_concurrent_requests`: u16 (optional)_ - How many tile requests may be in flight, at least 1. Defaults to `4`.

---

# TRANSFORM operations

---

## dem_colorize

Colours DEM tiles by elevation, the way MapLibre's `color-relief` layer colours them.

The ramp is a list of stops, `elevation:colour`, ascending by elevation in meters, such as `ramp="0:00a000,1000:c8b464,3000:ffffff"`. Between two stops the colour is interpolated linearly, and outside the ramp it is the colour of the nearest end. A colour is `RRGGBB` or, translucent, `RRGGBBAA`; a ramp with a translucent stop gives RGBA tiles, and one without gives RGB tiles. A JPEG source becomes PNG when the ramp is translucent.

Instead of stops, `ramp` takes the name of a ready-made ramp. Each is muted, so that a hillshade on top of it stays legible:

- `default`, the default: a hypsometric tint, shades of blue up to sea level, then green, yellow and brown up to white peaks. Sea level itself is blue, for DEMs that store the sea as 0 m, and so is land below it: `-11000:24507e,-200:8cb4d8,0:bcd8ec,0.01:a8c896,300:cad6a2,800:e4dcae,1500:d6bf98,2500:bea58a,4000:e4e0dc,6000:ffffff`.
- `alpine`: land only, for mountains, from valley green over meadows and brown rock to snow from about 3800 m, and valley green below sea level: `0:a9c39a,500:c6d4a4,1000:dcd9a8,1500:cdbb8f,2000:b7a184,2500:a99c93,3000:cfcbc7,3800:f4f3f1,4500:ffffff`.
- `bathymetry`: sea only, pale blue at the coast to dark blue in the deep sea, and transparent on land, to lie under a ramp for the land: `-11000:0b2545,-6000:13315c,-4000:1d4e89,-2000:3a74b0,-500:6fa3d4,-200:9cc3e6,0:cfe3f3,0.01:cfe3f300`.
- `grayscale`: black in the deep sea, dark grey at sea level and white from 4000 m: `-11000:000000,0:333333,4000:ffffff`.

For a coloured relief, give `dem_hillshade` a `ramp`, which reads and decodes the source once. To draw something between the colours and the shading, stack this under a `dem_hillshade` with `from_stacked_raster`, which lays its first source over the others.

### Parameters

- _`ramp`: elevation:RRGGBB,... (optional)_ - Colour stops, as `elevation:colour,…`, or a ramp name such as `alpine`. Defaults to `default`.
- _`encoding`: DemEncoding (optional)_ - Values: `mapbox`, `terrarium`. DEM encoding of the source. Defaults to the encoding its tile schema implies.

---

## dem_contour

Draws contour lines from DEM tiles, as vector tiles.

The tiles have one layer with one feature per height, which holds all the lines at that height. Its properties are the ones maplibre-contour gives its lines, so a style written for one works for the other: `ele` is the height in `unit`, and `level` is 1 for major lines and 0 for the minor ones between them.

`intervals` says at which heights lines are drawn at each zoom level, as a list of `zoom:minor/major`. In `9:500/1000,12:100/500`, zoom 9 to 11 have a line every 500 m, of which every second is major, and from zoom 12 on there is one every 100 m, of which every fifth is major. Zoom levels below the first in the list get no tiles. The default was chosen on steep ground at global scale. On flat land its steps can be too large for any line at all, so a map of a flat region wants smaller ones:

```vpl
from_container filename="dem.versatiles" | dem_contour intervals="8:50/100,10:20/100,12:5/25"
```

Intervals far too small for a zoom level, such as 10 m at zoom 6 in the Himalaya, are an error rather than a tile of several megabytes.

There are tiles up to the highest zoom level of the DEM. To go on from there with the finer intervals of higher levels, put `dem_overscale level_max=14` in front.

With one interval, as in `12:100`, all lines have `level` 0. With more than two, `level` is the index of the last one that divides the height. With `unit=feet` the intervals are feet too, and have to be given, since the default is meant for meters.

The heights are averaged over 2 × 2 pixels first, which softens the steps in rounded heights, such as those of `dem_quantize`. The lines are then simplified to within `simplify` pixels, which about halves the size of a tile, and rings shorter than `min_length` are left out, since on flat land they are mostly noise. Both are in pixels of the DEM tile, unlike the tile-pixels of `from_geo`. A larger `simplify` gives smaller tiles, but can make lines cross where they lie close together.

There is no line at a height of 0, unless `zero_line` asks for one. On land near sea level it would wind around every dike and road, and it isn't the coastline either: a height equal to that of a line counts as above it, so where a DEM stores the sea as 0 m, the line only surrounds land below sea level. The other lines below sea level are drawn as usual.

The tiles get the schema `versatiles/contours@1.0`, whose heights are in meters and whose `level` is 0 or 1. With other names for the layer or the properties, with `unit=feet`, or with more than two intervals, it is `other`.

Lines meet exactly at the edges of the tiles, and run on for one pixel beyond them. Transparent pixels have no height, as in the tiles of `from_gdal_dem`, so lines end where the data does. A tile without any lines is left out. The tiles are read in chunks, as by `dem_hillshade`.

These MapLibre layers draw the major lines thicker and write their height on them. Contour lines are jagged, and MapLibre leaves out a label where the line bends too much below it. With the defaults of `symbol-spacing` and `text-max-angle` about half of the labels or more go missing, so both are set here. The font has to be one that the `glyphs` of the style offer:

```json
[
  {
    "id": "contour-lines",
    "type": "line",
    "source": "contours",
    "source-layer": "contours",
    "paint": {
      "line-color": "#8a4b1c",
      "line-opacity": 0.6,
      "line-width": ["case", [">=", ["get", "level"], 1], 1.3, 0.6]
    }
  },
  {
    "id": "contour-labels",
    "type": "symbol",
    "source": "contours",
    "source-layer": "contours",
    "filter": [">=", ["get", "level"], 1],
    "layout": {
      "symbol-placement": "line",
      "symbol-spacing": ["step", ["zoom"], 100, 13, 250],
      "text-field": ["concat", ["get", "ele"], " m"],
      "text-font": ["noto_sans_bold"],
      "text-max-angle": 70,
      "text-padding": 20,
      "text-size": 12
    },
    "paint": {
      "text-color": "#6b3710",
      "text-halo-color": "#ffffff",
      "text-halo-width": 2
    }
  }
]
```

### Parameters

- _`intervals`: zoom:minor/major,... (optional)_ - Spacing. Defaults to `4:1000/1000,9:500/1000,10:200/1000,12:100/500,13:50/250,14:20/100,15:10/50`.
- _`unit`: HeightUnit (optional)_ - Values: `meters`, `feet`. Unit of `intervals` and of the heights in the tiles. Defaults to `meters`.
- _`zero_line`: bool (optional)_ - Whether to draw the line at a height of 0 too. Defaults to `false`.
- _`layer`: String (optional)_ - Layer the lines are in. Defaults to `contours`.
- _`elevation_key`: String (optional)_ - Property that holds the height of a line. Defaults to `ele`.
- _`level_key`: String (optional)_ - Property that tells major lines from minor ones. Defaults to `level`.
- _`simplify`: 0 or more (optional)_ - Distance in DEM pixels a simplified line may stray, `0` for none. Defaults to `0.25`.
- _`min_length`: 0 or more (optional)_ - Length in DEM pixels below which a closed line is dropped. Defaults to `16`.
- _`encoding`: DemEncoding (optional)_ - Values: `mapbox`, `terrarium`. DEM encoding of the source. Defaults to the encoding its tile schema implies.

---

## dem_hillshade

Renders DEM tiles as hillshading, the way MapLibre's `hillshade` layer shades them.

The result is RGBA tiles that are transparent on flat ground and shade slopes by their steepness and the direction they face. They are an ordinary raster source for any map client. Unlike elevation tiles, they can be encoded lossily: with a following `raster_format format=webp quality=70`, a mountain tile at zoom 8 comes out about a quarter smaller than the elevation tile it is computed from, and with `format=avif quality=50` about 60 % smaller. Flat land is the exception: its faint alpha comes out smaller lossless, so for a large area add `lossless_if_smaller=true` to the WebP one, which picks lossy or lossless tile by tile.

The shading is MapLibre's default `standard` method, including the slope exaggeration it applies below zoom 15 and its correction for latitude, so a tile looks as a live `hillshade` layer would at the same zoom. The colours are given as `RRGGBB`, `RRGGBBAA` or `[r,g,b,a]`, and an alpha below `FF` makes that part of the shading lighter.

With a `ramp`, each pixel is the colour for its elevation with the shading drawn over it, which gives a coloured relief in one step. The ramp is written as in `dem_colorize`, which lists the ramps it can name, such as `default`, a hypsometric tint, or `alpine`. A ramp with only opaque stops gives RGB tiles, and a JPEG source stays JPEG; one with a translucent stop gives RGBA tiles, and a JPEG source becomes PNG.

The slopes at a tile's edge are computed with the pixels of the adjacent tiles, so there are no seams. The tiles are read in chunks, several ahead of the ones being shaded, and the edges of every tile are kept for the chunks next to it. Across the antimeridian the neighbour wraps around. Where there is none, at the poles or the edge of the data, the edge pixels are repeated.

`exaggeration` takes a list per zoom level as well as a single number, written as `quality` in `raster_format`, where each `zoom:value` applies from that zoom level upwards. `exaggeration="0:0.8,10:0.5"` shades zoom 0 to 9 more strongly than the zoom levels above. Below the first zoom level of a list, the value is `0.5`.

### Parameters

- _`azimuth`: f64 (optional)_ - Direction the light comes from, in degrees clockwise from north. Defaults to `335`.
- _`exaggeration`: 0..1 | zoom:0..1,... (optional)_ - Intensity of the shading, from 0 to 1, also per zoom level. Defaults to `0.5`.
- _`shadow_color`: RRGGBB | [r,g,b] (optional)_ - Colour of slopes facing away from the light. Defaults to `000000`.
- _`highlight_color`: RRGGBB | [r,g,b] (optional)_ - Colour of slopes facing the light. Defaults to `FFFFFF`.
- _`accent_color`: RRGGBB | [r,g,b] (optional)_ - Colour that accentuates steep terrain, such as cliffs and gorges. Defaults to `000000`.
- _`ramp`: elevation:RRGGBB,... (optional)_ - Colours under the shading, as `elevation:colour,…` or a ramp name. Defaults to none.
- _`encoding`: DemEncoding (optional)_ - Values: `mapbox`, `terrarium`. DEM encoding of the source. Defaults to the encoding its tile schema implies.

---

## dem_overscale

Creates the DEM tiles a source lacks by upscaling the tiles it has, as heights.

A tile the source has is passed on untouched. A tile it lacks is created from the nearest tile it has at a lower zoom level: the area is cut out and its heights are interpolated up to a full tile, then encoded without loss. This is how a DEM reaches the zoom levels a map asks for when its data ends lower, for a hillshade or contour lines that stay sharp at the edge of the data instead of disappearing.

It is `raster_overscale` for elevation tiles, with the same rules for where tiles are created: inside the source's bounds, up to `level_max`, and never below the source's lowest level. Unlike `raster_overscale`, it always scales heights, never colours, so a source without a DEM tile schema needs `encoding` rather than being scaled as an image; the result carries the tile schema of that encoding.

A following `raster_format` must keep `quality=100`, since a lossy encoder changes the heights.

### Parameters

- _`level_max`: 0-30 (optional)_ - Highest zoom level to create tiles at. Defaults to the source's highest.
- _`encoding`: DemEncoding (optional)_ - Values: `mapbox`, `terrarium`. DEM encoding of the source. Defaults to the encoding its tile schema implies.

---

## dem_overview

Generates lower-zoom DEM overview tiles by averaging 24-bit elevation values.

`raster_overview` averages the R, G and B channels independently, which is meaningless for a DEM: the channels are one number split across three bytes, so averaging them separately mixes the high byte of one pixel with the low byte of another. This operation decodes each pixel to its 24-bit raw elevation, averages that, and re-encodes.

Only the averaging differs. Read order, what a tile costs to build on demand, and the memory the intermediate levels use are all as described for [`raster_overview`](#raster_overview).

### Parameters

- _`level`: 0-30 (optional)_ - Zoom level to build the overview from. Defaults to the source's highest.
- _`encoding`: DemEncoding (optional)_ - Values: `mapbox`, `terrarium`. DEM encoding of the source. Defaults to the encoding its tile schema implies.

---

## dem_quantize

Quantizes DEM raster tiles by rounding elevations to a per-tile power-of-two step.

Discarding low bits that carry no usable signal makes the tiles compress much better. The step is derived per tile from two physical criteria — `elevation_error` relative to the pixel's ground size, and `slope_error` — and the stricter of the two wins. The slope criterion applies to the slope as MapLibre shades it, which exaggerates slopes below zoom 15 (64× at zoom 0).

Values are rounded to the nearest multiple of the step rather than truncated, which halves the worst-case elevation error and removes the downward bias at no cost in size. Single-pass: no scan of the data first.

### Parameters

- _`elevation_error`: f64 (optional)_ - Allowed elevation error as a fraction of the pixel's ground size. Defaults to `0.1`.
- _`slope_error`: f64 (optional)_ - Largest slope change in degrees, as MapLibre shades it, quantization may add. Defaults to `1.0`.
- _`encoding`: DemEncoding (optional)_ - Values: `mapbox`, `terrarium`. DEM encoding of the source. Defaults to the encoding its tile schema implies.

---

## dem_slope

Colours DEM tiles by how steep the terrain is.

Each pixel takes the colour of its slope, the angle between the ground and the horizontal, whichever way the slope faces. The slope is measured over the pixel and its eight neighbours, as Horn's method does, with the size of a pixel on the ground corrected for latitude. Unlike `dem_hillshade`, it is not exaggerated at low zoom, so a slope of 30° is 30°. At low zoom a pixel spans kilometers, though, and averages a mountainside with the valley below it, so steep terrain only shows as steep at a zoom where a pixel is a few tens of meters across.

The ramp is a list of stops, `slope:colour`, ascending by slope in `unit`: degrees from 0 to 90, or percent, where 100 % is 45° and a cliff is unbounded. Between two stops the colour is interpolated linearly, and outside the ramp it is the colour of the nearest end. A colour is `RRGGBB` or, translucent, `RRGGBBAA`; a ramp with a translucent stop gives RGBA tiles, and one without gives RGB tiles. A JPEG source becomes PNG when the ramp is translucent.

Instead of stops, `ramp` takes the name of a ready-made ramp. Its stops are in degrees whatever `unit` says, so a name gives the same picture in either unit:

- `default`, the default: matplotlib's `magma`, a heat gradient from black on flat ground over purple, pink and peach to cream at 90°. The stops follow a square root, so gentle slopes get more of the ramp and cliffs still stand out: `0:000004,1.4:1c1044,5.6:4f127b,12.7:812581,22.5:b5367a,35.2:e55064,50.6:fb8761,68.9:fec287,90:fcfdbf`.

To lay slope classes over a map, leave the gentle slopes transparent, as in this ramp for steepness classes from 30°:

```vpl
dem_slope ramp="0:00000000,29.9:00000000,30:ffff00,35:ff8000,40:ff0000,45:800080"
```

The slopes at a tile's edge are computed with the pixels of the adjacent tiles, so there are no seams. The tiles are read in chunks, as by `dem_hillshade`. Where there is no neighbour, at the poles or the edge of the data, the edge pixels are repeated, which makes the outermost pixels flatter.

### Parameters

- _`unit`: SlopeUnit (optional)_ - Values: `degree`, `percent`. Unit the stops of `ramp` are in, which a ramp name ignores. Defaults to `degree`.
- _`ramp`: slope:RRGGBB,... (optional)_ - Colour stops, as `slope:colour,…`, or a ramp name. Defaults to `default`.
- _`encoding`: DemEncoding (optional)_ - Values: `mapbox`, `terrarium`. DEM encoding of the source. Defaults to the encoding its tile schema implies.

---

## dem_tile_resize

Converts DEM tiles between 256 and 512 pixels by splitting or merging them.

The counterpart to `raster_tile_resize` for elevation data: downscaling averages the decoded 24-bit elevation rather than the R, G and B channels separately, which for a DEM would mix the high byte of one pixel with the low byte of another.

The zoom levels shift as in `raster_tile_resize`: splitting moves each tile one level up, except level 0, which is downscaled; merging moves four tiles one level down, so the source's level 0 is not used — level 0 of the result is merged from the source's level 1.

### Parameters

- **`tile_size`: TileSize (required)** - Values: `256`, `512`. Target tile size in pixels, which must differ from the source's.
- _`encoding`: DemEncoding (optional)_ - Values: `mapbox`, `terrarium`. DEM encoding of the source. Defaults to the encoding its tile schema implies.

---

## filter

Filters tiles by bounding box, zoom range, or the coordinates present in another container.

Every parameter narrows the tile set, except `bbox_border`, which widens it. A `bbox_border=2` keeps a ring of tiles the bbox alone would have dropped; those tiles lie outside the crop, so the advertised bounds are extended to cover them and a client actually requests them.

That ring matters wherever a cropped tileset is rendered rather than just stored: without it, labels and geometry near the edge have no neighbouring tiles to be laid out against.

`filename` takes the same path and URL syntax as `from_container`. Opening it to build the allow-list costs I/O when the pipeline is built, unlike every other parameter here.

### Parameters

- _`bbox`: [west,south,east,north] (optional)_ - Area to keep, in WGS84 degrees. Defaults to the source's own bounds.
- _`bbox_border`: u32 (optional)_ - Ring of extra tiles kept around `bbox`, per zoom level. Requires `bbox`. Defaults to `0`.
- _`level_min`: 0-30 (optional)_ - Lowest zoom level to keep. Defaults to the source's lowest.
- _`level_max`: 0-30 (optional)_ - Highest zoom level to keep. Defaults to the source's highest.
- _`filename`: path or URL (optional)_ - Tile container whose coordinates act as an allow-list. Defaults to no allow-list.

---

## meta_update

Overwrites fields of the source's TileJSON metadata.

Three ways to supply the new values, applied in that order: a whole document via `tilejson` or `tilejson_file` replaces the source's, `tilejson_update` or `tilejson_update_file` is laid over it, and the individual parameters below override whatever the first two produced.

Each of those pairs is mutually exclusive: `tilejson` with `tilejson_file`, `tilejson_update` with `tilejson_update_file`, `vector_layers` with `vector_layers_file`. The `_file` form exists to avoid quoting JSON inline.

Every field the update carries replaces the one below it, including `bounds` and the zoom range — an update that could only widen them would not be able to narrow a tileset's declared extent. Fields the update does not mention are left as they were. `vector_layers` named in the update replace the ones below; layers it does not name are kept.

A `schema` need not be one of the listed values. Any other written as `<family>[/<subtype>][@<version>]` in lowercase is kept as it is, with a warning in case it is a typo, as it is when it comes from a TileJSON document.

The fields and their meaning follow the TileJSON 3.0.0 specification: <https://github.com/mapbox/tilejson-spec/tree/master/3.0.0>

### Parameters

- _`attribution`: String (optional)_ - Attribution text. Defaults to the source's.
- _`bounds`: [west,south,east,north] (optional)_ - Area covered, in WGS84 degrees. Defaults to the source's.
- _`center`: [lon,lat,zoom] (optional)_ - Where a client should open the map, as `[lon, lat, zoom]`. Defaults to the source's.
- _`description`: String (optional)_ - Description text. Defaults to the source's.
- _`fillzoom`: 0-30 (optional)_ - Zoom level from which clients should fill from the parent tile. Defaults to the source's.
- _`legend`: String (optional)_ - Legend text. Defaults to the source's.
- _`name`: String (optional)_ - Name of the tileset. Defaults to the source's.
- _`schema`: TileSchema (optional)_ - Values: `rgb`, `rgba`, `dem/mapbox`, `dem/terrarium`, `dem/versatiles`, `openmaptiles`, `shortbread@1.0`, `shortbread@1.1`, `versatiles/landcover@1.0`, `versatiles/contours@1.0`, `versatiles/bathymetry@1.0`, `versatiles/hillshade@1.0`, `versatiles/mountain_peaks@1.0`, `other`. What the tiles contain. Defaults to the source's.
- _`tilejson`: TileJSON as JSON (optional)_ - Complete TileJSON document, as a JSON string. Defaults to the source's metadata.
- _`tilejson_file`: path or URL (optional)_ - Path or URL of a complete TileJSON document. Defaults to the source's metadata.
- _`tilejson_update`: TileJSON as JSON (optional)_ - Partial TileJSON document to merge on, as a JSON string. Defaults to merging nothing.
- _`tilejson_update_file`: path or URL (optional)_ - Path or URL of a partial TileJSON document. Defaults to merging nothing.
- _`vector_layers`: vector_layers as JSON (optional)_ - The `vector_layers` array as a JSON string. Defaults to the source's.
- _`vector_layers_file`: path or URL (optional)_ - Path or URL of the `vector_layers` array as JSON. Defaults to the source's.

---

## raster_flatten

Composites translucent raster tiles onto an opaque background colour.

### Parameters

- _`color`: RRGGBB | [r,g,b] (optional)_ - Background colour, as `RRGGBB` or `[r,g,b]`. Defaults to `FFFFFF`.

---

## raster_format

Sets the image format, quality and effort that raster tiles are encoded with.

The settings apply to every tile that has to be encoded anyway: one in another format, and one that an earlier step of the pipeline created or changed — upscaled, blended, resized, flattened. A tile that is already encoded in the target format is passed through untouched, which costs no time and, for a lossy format, no detail. So `… | raster_overscale | raster_format quality=70 effort=0` encodes the upscaled tiles quickly and leaves the tiles of the source as they are.

Set `force_reencode=true` to re-encode those tiles as well, e.g. to shrink an existing tileset with a lower `quality`.

`quality` and `quality_translucent` take a zoom-dependent list as well as a single number. In `quality="70,14:50,15:20"` the first value is the default and each `zoom:value` pair applies from that zoom level upwards — so zoom 0 to 13 use 70, zoom 14 uses 50, and zoom 15 and above use 20. A value without a zoom applies to the zoom after the previous one: `"70,50"` is 70 at zoom 0 and 50 from zoom 1 upwards. `quality` is ignored for PNG, which is always lossless.

In place of a number, a zoom level can take a range that a quality map chooses from: with `quality="70,16:30-50" quality_map="quality.png"`, zoom 16 and above use 30 where the map is black, 50 where it is white, and an interpolated quality in between. The map is an 8-bit grayscale PNG covering the Web Mercator world, square, with a power of two as its side, so that a pixel is a tile: in a map of 16384 pixels, a tile at zoom 14. A finer tile takes the pixel it lies in. A coarser tile covers several pixels and takes the highest quality any of them gives, so a tile with one white pixel in it is encoded as if it were all white. A plain number ignores the map.

For elevation tiles (tile schema `dem/…`), `quality` defaults to `100`: their channels are heights, and a lossy encoder would change them. `avif` and `jpg` have no lossless encoding, so converting elevation tiles into one of them needs a `quality` for every zoom level.

At a zoom level its list does not name, `quality_translucent` falls back to `quality`. `quality_translucent` is typically `100`: lossy encoders handle an alpha channel badly. Setting it makes every tile that is encoded be checked for opacity.

With `lossless_if_smaller=true`, each tile that is encoded is encoded twice, lossy with its `quality` and lossless, and the smaller of the two is kept. Which one wins depends on the tile, not the zoom level: hillshading of flat land, almost all of it faint alpha, comes out smaller lossless, and that of high relief smaller lossy. In a sample of the planet's hillshading at zoom 10 to 12, `quality=70 lossless_if_smaller=true` took 59 % of the bytes of `quality=70` alone, and the tiles came out lossless nine times out of ten. Encoding takes about 1.7 times as long. It needs `format=webp`, the only format that has both a lossy and a lossless encoding. A tile whose quality is `100` is encoded lossless only, once.

### Parameters

- _`format`: RasterTileFormat (optional)_ - Values: `avif`, `jpg`, `png`, `webp`. Format to encode the tiles into. Defaults to the source's.
- _`quality`: u8 | zoom:u8,... (optional)_ - Encoder quality, `0` (worst) to `100` (lossless). Defaults to the encoder's own.
- _`quality_translucent`: u8 | zoom:u8,... (optional)_ - Encoder quality for tiles with translucent pixels. Defaults to using `quality` throughout.
- _`quality_map`: path or URL (optional)_ - Grayscale PNG that chooses a value within each quality range. Defaults to none.
- _`effort`: 0-100 (optional)_ - Encoder effort, `0` is fastest and `100` smallest. Defaults to the encoder's own.
- _`force_reencode`: bool (optional)_ - Whether to re-encode tiles that are already encoded in the target format. Defaults to `false`.
- _`lossless_if_smaller`: bool (optional)_ - Whether to also encode each tile lossless and keep the smaller of the two. Defaults to `false`.

---

## raster_levels

Adjusts the saturation, contrast, brightness and gamma of raster tiles.

They apply in that order, whichever of them are given, so a set of values always means the same.

```vpl
from_container filename="satellite.versatiles" | raster_levels saturation=0.65 brightness=65 gamma=1.1
```

Saturation moves each colour channel towards the pixel's grey value, its Rec. 709 luma `0.2126 r + 0.7152 g + 0.0722 b`, or away from it above `1`. Greyscale images have no colour to change. Alpha is never changed.

### Parameters

- _`brightness`: -255..255 (optional)_ - Offset added to every channel. Defaults to `0.0`.
- _`contrast`: above 0 (optional)_ - Factor applied around mid-grey. Defaults to `1.0`.
- _`gamma`: above 0 (optional)_ - Gamma exponent. Defaults to `1.0`.
- _`saturation`: 0 or more (optional)_ - Factor applied to each colour's distance from grey; `0` gives greyscale. Defaults to `1.0`.

---

## raster_mask

Makes raster pixels outside a GeoJSON polygon transparent.

With `invert=true` the pixels inside it become transparent instead, which cuts a hole into the map:

```vpl
from_container filename="satellite.versatiles" | raster_mask geojson="city.geojson" invert=true
```

The buffer always grows what stays visible, so inverted, a positive buffer shrinks the hole and a negative one widens it. The blur band stays where it is, its ramp reversed.

The mask is not reprojected: coordinates outside the WGS84 range are refused, as is a `crs` member naming another projection. A mask written lat,lon is in range and cannot be detected — it masks the wrong part of the world.

Overlapping polygons in the GeoJSON are merged first, so an area covered twice stays inside.

The map continues across the 180° meridian, and so does the mask. Polygons cut there, as most global datasets are, are no edge of it where they meet, and a buffer or blur reaches across it.

`buffer` and `blur` are given in `unit`. `meters`, `km` and `miles` are distances on the ground. Web Mercator stretches the map towards the poles, so there such a distance covers more pixels than at the equator: twice as many at 60°. `px` are pixels of the tiles, the same at every latitude and every zoom level. A fade over the 8 pixels inside a coast is the same at every zoom level, too:

```vpl
from_container filename="satellite.versatiles" | raster_mask geojson="land.geojson" buffer=-4 blur=4 unit=px
```

A distance on the ground looks different at every zoom level: a fade that looks right at one is invisible or far too wide at another. So `buffer` and `blur` take a list per zoom level as well as a single number, written as `quality` in `raster_format`, where each `zoom:value` applies from that zoom level upwards:

```vpl
from_container filename="satellite.versatiles" | raster_mask geojson="land.geojson" buffer="0:-2,8:1.5,11:4" blur="0:2,8:1.5,11:4" unit=km
```

Below the first zoom level of a list, the value is `0`. All zoom levels share one copy of the geometry.

### Parameters

- **`geojson`: path or URL (required)** - Path or URL of a GeoJSON file holding a Polygon or MultiPolygon, in EPSG:4326 lon/lat degrees.
- _`buffer`: f64 | zoom:f64,... (optional)_ - How far to grow the mask, or shrink it if negative, in `unit`, also per zoom level. Defaults to `0`.
- _`blur`: f64 | zoom:f64,... (optional)_ - Width of the soft transition at the mask edge, in `unit`, also per zoom level. Defaults to `0`.
- _`unit`: MaskUnit (optional)_ - Values: `meters`, `km`, `miles`, `px`. Unit of `buffer` and `blur`: a distance on the ground, or pixels of the tiles. Defaults to `meters`.
- _`blur_function`: BlurFunction (optional)_ - Values: `linear`, `cosine`. Falloff curve across the `blur` band. Defaults to `linear`.
- _`invert`: bool (optional)_ - Whether to keep what lies outside the polygon instead of what lies inside. Defaults to `false`.

---

## raster_overscale

Creates the raster tiles a source lacks by upscaling the tiles it has.

A tile the source has is passed on untouched. A tile it lacks is created from the nearest tile it has at a lower zoom level: the area is cut out and scaled up. The result is blurry rather than detailed — the point is that every tile up to `level_max` has an answer, from the best data there is at that place. For a source with worldwide imagery at its low levels and aerial imagery for some regions on top, that fills in everything between.

Tiles are only created inside the bounds of the source, so set them with `meta_update bounds=…` in front if they are missing or too wide. A tile that would be completely transparent is not created; a transparent tile the source has is passed on like any other. Nothing is created below the source's lowest level.

Elevation tiles are scaled as heights, not as colors, and encoded without loss. They are recognised by the tile schema of the source, `dem/mapbox` or `dem/terrarium`; set it with `meta_update schema=…` in front if the source does not declare it. A source with the schema `dem/versatiles` is refused: its tiles cannot be scaled as heights. `dem_overscale` does the same for elevation tiles only, and takes the encoding as a parameter instead.

A source whose bounds are the whole world is filled for the whole world, which is fine for serving and far too many tiles to write to a file at a high `level_max`.

The tiles created are encoded with the encoder's own settings, which aim at keeping detail these tiles do not have: at the default quality a created WebP tile is as large as one of the source's, and most of the time it takes to create goes into encoding it. Put `raster_format` behind this operation to change that, e.g. `raster_format quality=75 effort=0`. It reaches the created tiles only; the tiles of the source keep their bytes. Not for elevation tiles: a quality below 100 changes their heights.

### Parameters

- _`level_max`: 0-30 (optional)_ - Highest zoom level to create tiles at. Defaults to the source's highest.

---

## raster_overview

Generates the lower zoom levels of a raster pyramid by downscaling.

Every zoom level is built from the four tiles above it, down to zoom 0. Read depth-first — which is what a conversion does, unless the destination insists on another order — each tile is built exactly once.

Any other order produces the same tiles, at a different price. Tiles are built a 16x16 block at a time, so one tile at zoom `z` built from a cold start costs `256 * 4^(level - z)` source tiles — bounded by however many the source actually has under it, which for anything short of global coverage is far fewer. The block is not waste: its neighbours come out of it for free.

The consequence is that the first request into a region of a dense, deep pyramid is expensive and the rest are not. Over a zoom-14 world, one cold zoom-6 tile reads some sixteen million source tiles; over a city-sized source, the same request reads a handful. Serving a dense deep pyramid live is therefore not what this is for — convert once, serve the result.

Writing `.pmtiles` is the same situation, because that format stores tiles in an order this cannot produce for free; it succeeds, and says in the log what it is costing.

Levels are held in memory between being built and being consumed, within `VERSATILES_OVERVIEW_CACHE_MB` megabytes (default `2048`).

### Parameters

- _`level`: 0-30 (optional)_ - Zoom level to build the overview from. Defaults to the source's highest.

---

## raster_tile_resize

Converts raster tiles between 256 and 512 pixels by splitting or merging them.

Changing the tile size shifts the zoom levels with it, because the ground resolution of a pixel has to stay the same. `tile_size=256` splits each 512-pixel tile into four 256-pixel tiles one zoom level higher, except at level 0, which has no level below it to move to and is downscaled instead. `tile_size=512` merges four 256-pixel tiles into one 512-pixel tile one zoom level lower, so the result ends one level below the source. The source's level 0 would have to move to level −1 and is not used: level 0 of the result is merged from the source's level 1, the same area in more detail.

### Parameters

- **`tile_size`: TileSize (required)** - Values: `256`, `512`. Target tile size in pixels, which must differ from the source's.

---

## remap_coords

Relabels tile coordinates, correcting a source that uses TMS row order or `z/y/x` paths.

The three flags are applied in a fixed order — `flip_x`, then `flip_y`, then `swap_xy` — and between them reach all eight symmetries of the square: four rotations and four reflections, which is every relabelling that maps the tile grid onto itself. Because that set is closed, chaining two of these operations is never necessary; some single combination of the three flags does the same thing.

The combinations most likely to be wanted:

| `flip_x` | `flip_y` | `swap_xy` | result                    |
| -------- | -------- | --------- | ------------------------- |
| false    | true     | false     | TMS ↔ XYZ row order       |
| false    | false    | true      | `z/y/x` ↔ `z/x/y` layouts |
| true     | true     | false     | rotate 180°               |
| true     | false    | true      | rotate 90°                |

Unlike a global `--flip-y` flag, this applies to one source, so a pipeline can combine sources that disagree about their conventions.

### Parameters

- _`flip_x`: bool (optional)_ - Whether to mirror horizontally, so `x` becomes `2^z - 1 - x`. Defaults to `false`.
- _`flip_y`: bool (optional)_ - Whether to mirror vertically, so `y` becomes `2^z - 1 - y`. Defaults to `false`.
- _`swap_xy`: bool (optional)_ - Whether to exchange the axes, so `(x, y)` becomes `(y, x)`. Defaults to `false`.

---

## vector_branch

Runs part of each vector tile through other operations, chosen by an expression.

The features for which `expr` is true go through the first source, the `then` branch. The others go through the second, the `else` branch, or pass through unchanged when there is none. Both halves are then put back together into one tile, with the features of each layer in their original order.

```vpl
from_container filename="osm.versatiles"
  | vector_branch expr="$layer == 'place_labels'" [
      vector_mask geojson="berlin.geojson"
    ]
```

That cuts the place labels to Berlin and leaves every other layer as it was.

`expr` is written as in `vector_filter_features`, with names such as `$zoom`, `$layer`, `$type` and `$props` beside the feature's own properties; see there for the full list. It is answered for as much of a tile at once as it can be: an expression reading only `$zoom`, `$x` and `$y` sends each tile to one branch without decoding it, and one that also reads `$layer` but nothing of the feature sends whole layers.

A branch begins with a transform rather than a read, because it starts from the tiles arriving here. It may only contain operations that make each tile from that tile alone, such as filtering, masking or changing properties. An operation that reads other tiles, such as `vector_overzoom`, is refused; put it before or after the branch.

Branches nest, which is how to write an "else if". This keeps motorways in Germany, other streets in Berlin, and everything else everywhere:

```vpl
from_container filename="osm.versatiles"
  | vector_branch expr="$layer == 'streets' && kind == 'motorway'" [
      vector_mask geojson="germany.geojson",
      vector_branch expr="$layer == 'streets'" [
        vector_mask geojson="berlin.geojson"
      ]
    ]
```

### Sources

The branch for the features `expr` chooses, then optionally the branch for the others. Each begins with a transform and starts from the tiles arriving at this operation.

### Parameters

- **`expr`: CEL expression (required)** - Boolean expression choosing the features for the first branch.

---

## vector_filter_features

Drops vector features that do not satisfy a boolean expression.

The expression is evaluated for every feature of every layer. Most filters are written for one layer, so they go in a `vector_branch` that hands that layer over and leaves the others as they are:

```vpl
from_container filename="osm.versatiles"
  | vector_branch expr="$layer == 'place'" [
      vector_filter_features expr="name == 'Berlin'"
    ]
```

The same in one expression is `$layer != 'place' || name == 'Berlin'`, which keeps every feature of the other layers. The branch costs less, because it hands over whole layers without evaluating the expression for each of their features.

### Examples

The examples below show the operation on its own, as it would stand inside such a branch:

```vpl
vector_filter_features expr="name == 'Berlin'"
vector_filter_features expr="population >= 1000"
vector_filter_features expr="highway in ['primary','secondary']"
vector_filter_features expr="name.matches('^St\\.')"
vector_filter_features expr="name != null && name != ''"
vector_filter_features expr="$props['addr:street'] == 'Hauptstr.'"
```

### Expression language

`expr` is a boolean [CEL (Common Expression Language)](https://github.com/google/cel-spec) expression, evaluated once per feature.

**Types** — bool (`true`, `false`), int / uint (`42`, `-7`, `1000u`), double (`3.14`, `-0.5`, `1e-6`), string (`'hello'` or `"hello"`), list (`[1, 2, 3]`, `['a', 'b']`), map (`m['key']` or `m.key`), and `null`.

**Operators** — equality `==` `!=`, ordering `<` `<=` `>` `>=`, logical `&&` `||` `!`, membership `x in [1, 2, 3]`, and `s.matches('pattern')` for a regex in RE2 syntax, matched anywhere in `s`.

### Accessing feature properties

Properties whose names are valid CEL identifiers — letters, digits and underscore — are exposed as top-level variables:

```vpl
vector_filter_features expr="name == 'Berlin'"
```

For keys containing `:`, `-`, `.`, or anything else that is not an identifier, use the `$props` map:

```vpl
vector_filter_features expr="$props['addr:street'] == 'Hauptstr.'"
```

### Names starting with `$`

Some names describe a feature and where it is rather than the properties it carries. They start with `$`, which no property name can, so they never collide with one:

- `$zoom` — the zoom level of the tile being filtered, as an integer.
- `$x` and `$y` — the column and row of that tile, as integers.
- `$layer` — the name of the feature's layer, as a string.
- `$type` — the feature's geometry type: `'Point'`, `'LineString'` or `'Polygon'`, as in MapLibre's `geometry-type`, or `null` if the tile does not say. A tile does not tell one point from several, so a multipoint is `'Point'` too.
- `$id` — the feature's id, as an integer, or `null` if it has none.
- `$props` — all of the feature's properties, as a map.

`$type` and `$id` are stored beside the feature's geometry, so reading them does not decode it.

`$zoom` lets one expression keep different features at different zooms — which is how cartography actually reads a layer:

```vpl
vector_filter_features expr="kind in ['motorway','trunk'] || $zoom >= 12"
```

That keeps motorways everywhere and every other street only from z12. An expression that reads only `$zoom`, `$x` and `$y` is answered once per tile, and one that also reads `$layer` once per layer, rather than once per feature, so a plain zoom range is cheap:

```vpl
vector_filter_features expr="$zoom >= 14"
```

The bare words `zoom` and `props` are refused, because they meant `$zoom` and `$props` before the `$` was required. A feature property of either name is `$props.zoom` or `$props.props`. So are `_zoom`, `_x`, `_y`, `_layer`, `_type`, `_id` and `_props`, which are reserved because the names starting with `$` are read through them. Any other property, including ones named `layer`, `type`, `id`, `x` or `y`, is a bare identifier as usual.

### Missing keys

A property a feature does not carry resolves to `null` for identifier-safe access, so compare against `null` to say explicitly whether such features are kept or dropped:

```vpl
vector_filter_features expr="name != null && name != ''"
```

The `has()` macro asks the same question of an identifier-safe key, and `in` of any key:

```vpl
vector_filter_features expr="has($props.name)"
vector_filter_features expr="'addr:street' in $props"
```

### Evaluation failures

A feature is kept only when the expression evaluates to `true`. An expression that fails to evaluate, or that returns something other than a boolean, drops the feature — there is no separate error channel per feature, so a filter that cannot be answered filters nothing in.

The common way to reach that is an ordering comparison against a property that is absent or is not a number:

```vpl
vector_filter_features expr="population >= 1000"
```

A feature with no `population` compares `null` against a number and is dropped. Guard the comparison to say so deliberately:

```vpl
vector_filter_features expr="has($props.population) && $props.population >= 1000"
```

Equality and membership are safe without a guard: `==`, `!=` and `in` compare across types and return `false` rather than failing. Ordering comparisons — `<` `<=` `>` `>=` — are the ones that fail, and a `has()` guard does not rescue a property that is _present_ but holds a string, because `&&` short-circuits only on `false`.

`is_num(x)` closes that gap. It asks whether a value is a number and answers rather than failing, so an ordering comparison can be made total:

```vpl
vector_filter_features expr="is_num($props.population) && $props.population >= 1000"
```

This is an extension rather than standard CEL, added because there is no other way to write the guard — `type()` does not exist here, and `int()` and `double()` answer by failing, which costs exactly what the guard was meant to avoid.

Besides comparisons, `&&`, `||`, `!`, `? :` and arithmetic, an expression can call the functions `size`, `max`, `min`, `string`, `int`, `uint`, `double`, `bytes` and `is_num`, the methods `contains`, `startsWith`, `endsWith` and `matches`, and the macros `has`, `all`, `exists`, `exists_one`, `map` and `filter`.

The [CEL language spec](https://github.com/google/cel-spec/blob/master/doc/langdef.md) has the full grammar. It also lists functions this build does not have, such as `timestamp`, `duration` and `type()`.

### Parameters

- **`expr`: CEL expression (required)** - Boolean CEL expression over the feature's properties.

---

## vector_filter_layers

Removes whole layers from vector tiles by name.

### Parameters

- **`filter`: [String,...] (required)** - Layer names to remove, for example `filter=["pois","ocean"]`.
- _`invert`: bool (optional)_ - Whether to keep the named layers instead of removing them. Defaults to `false`.

---

## vector_filter_properties

Removes feature properties from vector tiles by matching their names against a regex.

A property's name is matched with its layer as a prefix, in the form `layer_name/property_name`. That makes it possible to target one layer — `regex="^places/"` drops every property of the `places` layer — or to reach across all of them, as `regex="/name_.*$"` does for every property starting with `name_`.

### Parameters

- **`regex`: regex (required)** - Regular expression matched against each property's prefixed name.
- _`invert`: bool (optional)_ - Whether to keep the matching properties instead of removing them. Defaults to `false`.

---

## vector_mask

Cuts vector tiles to a GeoJSON polygon, keeping only what lies inside it.

Points outside the polygon are dropped, and lines and polygons are cut at its edge. A point exactly on the edge counts as inside. Properties are kept as they are.

```vpl
from_container filename="osm.versatiles" | vector_mask geojson="berlin.geojson"
```

Every layer is cut, and tiles outside the polygon are not produced at all. To cut only some layers, put the mask in a `vector_branch`. This keeps place names inside the region while country and state names stay on the whole map:

```vpl
from_container filename="osm.versatiles"
  | vector_branch expr="$layer == 'place_labels'" [
      vector_mask geojson="berlin-brandenburg.geojson"
    ]
```

With `invert=true` it keeps what lies outside the polygon instead, exactly what is dropped without it: a point or line on the edge is dropped, and so are the tiles the polygon covers. This leaves a hole for an overlay:

```vpl
from_container filename="osm.versatiles" | vector_mask geojson="city.geojson" invert=true
```

Tiles entirely on the kept side pass through without being decoded, and tiles entirely on the other side are dropped without being decoded, so only tiles on the edge are. Geometry in a tile's buffer is cut where it really lies, up to one tile beyond the tile's edge.

Cut geometry is rounded back to the tile grid, and a sliver that rounding collapses is dropped.

The mask is not reprojected: coordinates outside the WGS84 range are refused, as is a `crs` member naming another projection. Overlapping polygons in the GeoJSON are merged first, so an area covered twice stays inside.

### Parameters

- **`geojson`: path or URL (required)** - Path or URL of a GeoJSON file holding a Polygon or MultiPolygon, in EPSG:4326 lon/lat degrees.
- _`invert`: bool (optional)_ - Whether to keep what lies outside the polygon instead of what lies inside. Defaults to `false`.

---

## vector_overzoom

Serves vector tiles above the source's highest zoom level by clipping and rescaling.

A tile the source has is passed through unchanged. A tile above the source's highest level is clipped out of the source's tile at that level and its coordinates rescaled. No detail is added — the geometry is the parent's — but a client can keep zooming instead of hitting a blank map. A tile that would hold no features is not created.

Nothing is created at or below the source's highest level, and nothing from a tile further down: a vector tile the source lacks is a place with nothing in it. To overzoom from a lower level than the source's highest, put `filter level_max=…` in front.

`level_max` has to be set, and above the source's highest level: left out or lower, the operation has nothing to do and is refused. Each extra level quadruples the tile count.

### Parameters

- _`level_max`: 0-30 (optional)_ - Highest zoom level to serve, capped at `30`. Defaults to the source's highest, which is refused.
- _`buffer`: u32 (optional)_ - Clip buffer in tile-extent units, so edge-straddling features survive. Defaults to `80`.

---

## vector_reduce_to_style

Reduces vector tiles to what one or several MapLibre styles actually draw.

Reads each style, works out which source-layers it draws, which properties it reads and which features it filters to, then drops everything else. A Shortbread tileset reduced to a style that only ever reads `name` loses every `name_*` translation, and a layer drawn as plain geometry loses all of its properties while keeping its shapes.

The same reduction can be written by hand as `vector_filter_layers`, one `vector_filter_features` per layer, and `vector_filter_properties`. This does it in one pass instead: chaining twenty operations would decode and re-encode every tile twenty times to touch one layer each time.

**What it reads from the style**, for every visible style layer of this tileset:

- its `source-layer` and its `filter`;
- its `minzoom` and `maxzoom`, as the tile zooms MapLibre loads for them: rounded down, no lower than the style source's `minzoom`, and clamped to the lower of the tileset's maximum and the style source's `maxzoom`. MapLibre overzooms, so a style drawing addresses from z17 keeps them in the z14 tiles of a tileset that stops there;
- every property its `filter`, `paint` and `layout` read — through `get`, legacy filters, `{token}` strings and legacy `{"property": …}` functions — at the zooms it is drawn at, and the source's `promoteId` at every zoom.

A `ref` layer counts with what it takes from the layer it names, as MapLibre resolves it. Hidden style layers (`"visibility": "none"`) count for nothing: a map that shows one at runtime needs a style with it visible for the reduction.

**Several styles.** The result keeps everything that at least one of them draws, so all of them work with the same tiles. That costs little if the styles differ in their colors or in the language of their labels: the world up to z6, reduced to all VersaTiles themes in five languages, is 3 % larger than reduced to one of them.

**Which tileset.** Only the style layers drawing this tileset count. A style that draws a single vector tileset uses that one; style sources with the same `url` or `tiles` are one tileset, and naming one names all of them. A style drawing several needs `source`, because nothing in it says which of them this tileset is. If several styles call the tileset by different IDs, list all of them.

**The reduction may keep features the style never draws; it never drops one it does.** Anything in the style that cannot be read widens toward keeping:

- a filter it cannot read keeps every feature in that layer's zoom range — `match`, `case`, `coalesce`, the geometry type (`$type`, `["geometry-type"]`), the feature ID, `zoom`, string operations, and a modern `in` that tests a substring;
- a property read by a computed name (`["get", ["concat", …]]`) or through `["properties"]` keeps every property of that source-layer;
- a feature that passes the filter but draws nothing, such as an icon that resolves to none, is kept, and so is every geometry type, whichever the layer type draws;
- a property is kept on every feature of its source-layer, not only on the features of the style layer that reads it, and `to-boolean` keeps `""`, `0` and `false`.

What would reduce the tileset to nothing is refused instead, for each style: one that draws none of the tileset's layers, several tilesets without `source`, or only hidden layers.

### Parameters

- **`style`: path or URL | [path or URL,...] (required)** - Path or URL of the MapLibre style JSON the tileset should be reduced to, or a list of them.
- _`source`: [String,...] (optional)_ - IDs of the style sources this tileset is. Defaults to each style's only vector tileset.

---

## vector_rename_layer

Renames a layer of vector tiles.

The layer gets its new name in the tiles and in the `vector_layers` of the metadata. Its features, properties and zoom range stay as they are.

A name that another layer already has is refused. To put two layers together, rename the layer in a source of its own and use `from_merged_vector`.

The tile schema stays the one the source declares. If the new name makes the tiles follow another one, set it with `meta_update`:

```vpl
from_container filename="hillshade.versatiles"
  | vector_rename_layer from="hillshade-vectors" to="hillshade"
  | meta_update schema="versatiles/hillshade@1.0"
```

### Parameters

- **`from`: String (required)** - Name of the layer to rename.
- **`to`: String (required)** - New name of the layer, which no other layer may have.

---

## vector_repair

Repairs vector tiles so that they conform to MVT 2.1.

Always fixed: missing `extent` and `version` fields, duplicate layer names, inverted polygon winding, and degenerate rings.

Tiles the validator considers clean pass through unchanged — the original encoded blob is forwarded without re-encoding — so this operation is cheap on conformant input.

Without `drop_offenders`, a layer holding a feature whose geometry cannot be decoded keeps its original geometry bytes, while the structural fixes are still applied to it.

### Example

```vpl
from_container filename="bad.versatiles" | vector_repair
from_container filename="bad.versatiles" | vector_repair drop_offenders=true
```

### Parameters

- _`drop_offenders`: bool (optional)_ - Whether to remove features whose geometry cannot be decoded. Defaults to `false`.

---

## vector_update_properties

Joins tabular data onto vector features, matching on an id column.

Each row of a CSV or TSV file is matched to the features whose `id_field_tiles` property equals the row's `id_field_data` column, and the row's remaining columns become properties on those features. This is how a published statistics table is attached to the geometry it refers to — see `from_grid` and `from_h3` for generating that geometry.

Cells that look like numbers become numbers. A `decimal_separator` only changes cells that are numbers, so text such as `Berlin, Mitte` stays as it is.

### Parameters

- **`data_source_path`: path or URL (required)** - Path or URL of the CSV or TSV file, which must have a header row.
- **`layer_name`: String (required)** - Name of the layer whose features are updated.
- **`id_field_tiles`: String (required)** - Feature property holding the id to match on.
- **`id_field_data`: String (required)** - Column in the data file holding the id to match on.
- _`replace_properties`: bool (optional)_ - Whether to replace a feature's properties instead of merging. Defaults to `false`.
- _`remove_non_matching`: bool (optional)_ - Whether to drop features that match no row, or lack the id field. Defaults to `false`.
- _`include_id`: bool (optional)_ - Whether to keep the id column among the written properties. Defaults to `false`.
- _`field_separator`: char (optional)_ - Character separating a row's fields. Defaults to `,` for `.csv` and a tab for `.tsv`.
- _`decimal_separator`: char (optional)_ - Decimal separator for parsing numbers, so `,` reads `1.234,56` as 1234.56. Defaults to `.`.
