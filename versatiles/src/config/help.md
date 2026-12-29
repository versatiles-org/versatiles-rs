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
