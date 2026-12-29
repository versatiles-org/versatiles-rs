# VersaTiles Server Configuration

The VersaTiles server uses a YAML configuration file to control its behavior. This file lets you customize the server's network settings, security policies, static content, and tile sources. You provide the configuration file when starting the server with the `--config` option:

```shell
versatiles serve --config server_config.yaml
```

Below is a complete example of a server configuration file with detailed explanations. All sections and fields are optional; default values are used when fields are omitted.

## Tile Sources

Tile sources can be specified as:

- **Local files**: `.versatiles`, `.mbtiles`, `.pmtiles`, or `.tar` containers
- **Remote URLs**: HTTP/HTTPS URLs to tile containers
- **VPL pipelines**: `.vpl` files for advanced tile processing (see `versatiles help pipeline`)

Example with different source types:

```yaml
tiles:
  - name: osm
    src: osm.versatiles
  - name: remote
    src: https://example.org/tiles.pmtiles
  - name: processed
    src: pipeline.vpl
```

VPL (VersaTiles Pipeline Language) allows you to define complex tile processing pipelines that can merge, filter, transform, and recompress tiles from multiple sources. For detailed VPL documentation, run `versatiles help pipeline`.

## Styles

A server can build [MapLibre styles](https://maplibre.org/maplibre-style-spec/) for its own tiles, in every theme and language of [@versatiles/style](https://github.com/versatiles-org/versatiles-style). This needs a build with the Cargo feature `styles`, which contains a JavaScript engine to run that library. The release binaries, the packages and a plain `cargo install` don't have it, and refuse to start with a `styles` section. To compile one: `cargo install versatiles --features styles`.

```yaml
styles:
  base_url: https://maps.example.org
```

This is enough for:

| URL                                        | Style                                       | Tile sources                     |
| ------------------------------------------ | ------------------------------------------- | -------------------------------- |
| `/assets/styles/{theme}/style.json`        | a theme, such as `colorful`, in local names | `osm-vector`                     |
| `/assets/styles/{theme}/{language}.json`   | the same in one language, such as `de`      | `osm-vector`                     |
| `/assets/styles/satellite/style.json`      | satellite images with labels in local names | `satellite-raster`, `osm-vector` |
| `/assets/styles/satellite/{language}.json` | the same in one language                    | `satellite-raster`, `osm-vector` |
| `/assets/styles/satellite/nooverlay.json`  | only the satellite images                   | `satellite-raster`               |
| `/assets/styles/index.json`                | the list of styles (not with `disable_api`) |                                  |

These are the URLs of the [frontend specification](https://docs.versatiles.org/compendium/specification_frontend.html), which also describes the list. The languages are those in the tiles, and only their exact codes work: an app picks one from the list. The query of a URL is ignored.

`list` replaces these styles with your own:

```yaml
styles:
  base_url: https://maps.example.org
  list:
    - name: print
      builder: osm
      options: { theme: gray, text: { language: de } }
    - name: "{theme}/{language}"
      builder: osm
      languages: [local, en, de]
```

- `name` decides the URL. `print` is the style `/assets/styles/print/style.json`, and `print/dark` is the file `dark.json` in the same folder. `{theme}/{language}` has a `style.json` for every theme and a file for each of its languages. An entry can't set in `options` what a placeholder sets.
- `languages` limits `{language}`. `local` stands for local names and is the `style.json`. Without it, that is the first language.
- `options` are passed to the builder `osm` or `satellite` unchanged. A mistake there is found when the style is first requested: the answer is 500, and the reason is in the log.
- Tile sources are found by the names `osm-vector`, `satellite-raster`, `landcover-vector`, `contour-vector`, `bathymetry-vector` and `elevation-raster`. An alias is enough. For another name, set `options: { urls: { osm: /tiles/NAME/tiles.json } }`. A style whose main tiles are missing isn't offered, and the log says why.
- Fonts and icons come from `/assets/glyphs/` and `/assets/sprites/`, which a bundle of [versatiles-frontend](https://github.com/versatiles-org/versatiles-frontend) has. Add one as a static source.

Styles are built when they are requested, not at the start, and kept in a cache of at most 16 MB. Other files below `/assets/styles/` still come from the static sources, but a style wins over a file with the same path, and so does the list: it has only the styles that the server builds. If it builds none, a static `index.json` is served.

Every style is also available as `/styles/{name}.json`, as in version 5.21, where `{language}` can be `local`: `/styles/colorful.de.json` is `/assets/styles/colorful/de.json`. `/styles/index.json` lists the entries with these URLs.

```yaml
# Optional HTTP server configuration
server:
  # Optional IP address to bind to
  # Defaults to "0.0.0.0"
  ip: 0.0.0.0

  # Optional HTTP server port
  # Defaults to 8080
  port: 8080

  # Optional flag to prefer faster compression over smaller size
  # Defaults to false (smaller compression)
  minimal_recompression: false

  # Optional flag to disable `/tiles/index.json`, the list of tile sources
  # Defaults to false (serving the list); `/status` is always served
  disable_api: false

  # Optional flag to serve files that symlinks point to outside the served folder
  # Defaults to false (a symlink may not leave the folder)
  follow_symlinks: false

  # Optional `Cache-Control` header sent with tiles and `tiles.json`
  # Defaults to "public, max-age=2419200, no-transform" (four weeks)
  #
  # Tile URLs are stable — built from a mount name and a coordinate — so a
  # client answers from its own cache when the tiles behind a mount change.
  # Four weeks suits a public, CDN-fronted server; a preview or a test
  # harness serving tiles that change wants something shorter, e.g.
  # "no-cache". Static files have their own `cache_control` per `static`
  # entry, which defaults to "no-cache".
  cache_control: public, max-age=2419200, no-transform

# Optional Cross-Origin Resource Sharing (CORS) settings
cors:
  # Allowed origins for CORS requests
  # Defaults to `["*"]` (all origins allowed).
  # Supports:
  # - `*` to allow all origins
  # - Exact origins like `https://example.com`
  # - Subdomains like `https://*.example.com` (matched on host labels)
  # - Any port on one host like `https://example.com:*`
  # - `null` for the null origin (sandboxed iframes, `file://`)
  # - Regular expressions enclosed in slashes like `/^https:\/\/example\.com$/`
  #
  # Any other use of `*` is refused at startup, with a replacement in the
  # error: `https://example.com*`, `*example.com` and a scheme-less
  # `*.example.com` matched raw string edges rather than the parts of an
  # origin. A regular expression has to be anchored with `^...$`.
  allowed_origins:
    - "https://example.org"
    - "https://*.example.net"

  # Optional duration for preflight cache in seconds
  # Defaults to 86400 (1 day)
  max_age_seconds: 86400

# Optional extra HTTP response headers to add to every response
# "Every" includes a 404 and an error, so this is not the place for
# `Cache-Control`: set that with `server.cache_control`
extra_response_headers:
  Timing-Allow-Origin: "*"
  X-Robots-Tag: noindex

# Optional list of static content sources
static:
  - # Path to static files, archive (e.g., .tar.gz) or directory containing assets
    src: ./frontend.tar

    # Optional URL prefix where static files will be served
    # Defaults to root ("/")
    prefix: /

    # Optional `Cache-Control` header sent with these files
    # Defaults to "no-cache": a browser checks every time, and an unchanged
    # file costs an empty 304. Static URLs stay the same when the files
    # change, so a longer value keeps old files in browsers after an update.
    # `server.cache_control` does not apply to static files.
    cache_control: no-cache

    # Optional list of path patterns for files whose path contains a version
    # Matching files are sent with "public, max-age=31536000, immutable"
    # instead of `cache_control`: their content never changes under that URL.
    # A pattern is a path inside this source, without `prefix`: `*` matches
    # within one segment, `**` across segments. Let a pattern match only
    # versioned folders (`assets/lib/*@*/**`, never `assets/lib/**`): an
    # outdated pattern then matches nothing, and files fall back to
    # `cache_control` instead of staying in browsers for a year.
    immutable: ["assets/lib/*@*/**"]

# Optional list of tile sources
tiles:
  - # Optional name identifier for this tile source
    # Tiles will be available under `/tiles/{name}/...`
    # Defaults to the basename (e.g., "osm" for "osm.versatiles")
    name: osm

    # Path or URL to the tile data source
    # Can be a local file (.versatiles, .mbtiles, .pmtiles, .tar),
    # a remote URL, or a VPL pipeline file (.vpl).
    src: osm.versatiles

    # Optional list of other names the same tiles are served under, such as
    # names the source had before it was renamed
    # `/tiles/{alias}/{z}/{x}/{y}` serves the same tiles, and
    # `/tiles/{alias}/tiles.json` points to the URLs under `name`, so clients
    # that load the TileJSON move to the new name.
    # `/tiles/index.json` lists only `name`.
    aliases: [openstreetmap]

# Optional MapLibre styles for the tile sources, built on request
# Only for builds with the Cargo feature `styles`, which the release
# binaries don't have. Any other build refuses to start with this section.
styles:
  # Public URL of this server, for the absolute URLs in the styles
  # Required, unless `--styles-base-url` is given. It may contain a path.
  base_url: https://maps.example.org

  # Optional list of styles
  # Defaults to every theme and the satellite map, each in every language,
  # and the satellite images alone
  list:
    - # URL of the style: `print` is `/assets/styles/print/style.json`
      # The client chooses what is a placeholder: `{theme}` is any theme of the
      # builder, `{language}` any language in the tiles. Local names are the
      # `style.json`, so this is `/assets/styles/colorful/style.json`, with
      # `de.json` in the same folder for German.
      # The first entry that matches a request is used.
      name: "{theme}/{language}"

      # Builder: `osm`, or `satellite` for imagery with labels
      builder: osm

      # Optional options of the builder, as in https://github.com/versatiles-org/versatiles-style
      options: { layers: { pois: { minZoom: 14 } } }

      # Optional list of themes that `{theme}` is limited to
      themes: [colorful, gray-dark]

      # Optional list of languages that `{language}` is limited to
      languages: [local, en, de]
```
