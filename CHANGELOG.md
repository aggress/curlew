# Changelog

Notable changes to Curlew, newest first. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and versions follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html); while Curlew is 0.x, a minor
release may change config keys, and its notes name each one.

## [Unreleased]

### Added

- The first public release. Curlew ran privately before this, up to 0.9.19; that history isn't public.

### Changed

- `[ui] theme_dir`: an optional theme kit (kit.css, kit-theme.js, kit.js, fonts/, birds/) read at start and served
  under `/theme/`, in place of the built-in look. 0.9 builds compiled a kit in.
- `[ui] house_apps` is now `[ui] apps`, served at `/theme/apps.js` with a kit; the old name is accepted for this
  release.
- The built-in look saves the light/dark choice as `curlew-theme` in the browser's localStorage.
- `curlew relay --phl` is now `--messenger`, with no default; the old flag is accepted for this release.
