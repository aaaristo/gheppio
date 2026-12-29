# Changelog

All notable changes to this project are documented in this file.

## [Unreleased]

## [0.0.2](https://github.com/aaaristo/gheppio/compare/v0.0.1...v0.0.2) - 2026-12-29

### Added

- search by meaning, and indexes above 375 MB ([#7](https://github.com/aaaristo/gheppio/pull/7))

### Other

- say that Gheppio is built on Rondine and Tantivy ([#6](https://github.com/aaaristo/gheppio/pull/6))

## [0.0.1](https://github.com/aaaristo/gheppio/releases/tag/v0.0.1) - 2026-12-29

First release. Tested locally only, not on a real cloud.

### Added

- create indexes with text, keyword and date fields; add, replace and delete documents
- search with words, phrases, prefixes, exclusions, fields and filters, ranked with BM25
- version numbers, so that a late change never replaces a newer one
- background merging and clean-up
