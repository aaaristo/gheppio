# Changelog

All notable changes to this project are documented in this file.

## [Unreleased]

## [0.0.7](https://github.com/aaaristo/gheppio/compare/v0.0.6...v0.0.7) - 2027-01-02

### Added

- run on Azure and Google Cloud. Tested with small indexes, on Azure also with 100 MB ([#17](https://github.com/aaaristo/gheppio/pull/17))
- the right size of search groups on Cloudflare by default: `GHEPPIO_GROUP_MB` no longer has to be set in your own project ([#17](https://github.com/aaaristo/gheppio/pull/17))

### Changed

- **breaking:** needs Rondine 0.0.18, also in the project that deploys Gheppio. Such a project now adds it with `cargo add gheppio`, without a crate in between ([#17](https://github.com/aaaristo/gheppio/pull/17))

## [0.0.6](https://github.com/aaaristo/gheppio/compare/v0.0.5...v0.0.6) - 2026-12-31

### Added

- large indexes are split automatically and searched in groups at the same time. Tried with 1 GB on AWS and Cloudflare:
  a typical search takes 1 s and 3 s ([#15](https://github.com/aaaristo/gheppio/pull/15))
- settings `GHEPPIO_GROUP_MB` and `GHEPPIO_FAN_OUT`. A project of your own that runs Gheppio on Cloudflare should set
  `GHEPPIO_GROUP_MB` to 32 ([#15](https://github.com/aaaristo/gheppio/pull/15))

### Changed

- needs Rondine 0.0.12 ([#15](https://github.com/aaaristo/gheppio/pull/15))

### Fixed

- adding documents to a large index is much faster, and no longer exceeds the computing time of a Worker at 1 GB
  ([#15](https://github.com/aaaristo/gheppio/pull/15))

## [0.0.5](https://github.com/aaaristo/gheppio/compare/v0.0.4...v0.0.5) - 2026-12-30

### Added

- delete an index with `DELETE /indexes/{index}`. Its name can be used again at once
  ([#13](https://github.com/aaaristo/gheppio/pull/13))

### Changed

- **indexes of earlier versions must be created again**, because files and rows are stored under other names. This version
  can neither read nor delete them ([#13](https://github.com/aaaristo/gheppio/pull/13))

## [0.0.4](https://github.com/aaaristo/gheppio/compare/v0.0.3...v0.0.4) - 2026-12-30

### Added

- run on Cloudflare ([#11](https://github.com/aaaristo/gheppio/pull/11)). Searches in indexes of 100 MB are still slow
  there, 0.8 to 7 s

### Fixed

- making vectors no longer exceeds the computing time of a Worker ([#11](https://github.com/aaaristo/gheppio/pull/11))

## [0.0.3](https://github.com/aaaristo/gheppio/compare/v0.0.2...v0.0.3) - 2026-12-30

### Fixed

- indexing under a steady load no longer repeats work: on AWS it took about a ninth of the computing time, and requests
  were no longer refused ([#9](https://github.com/aaaristo/gheppio/pull/9))

## [0.0.2](https://github.com/aaaristo/gheppio/compare/v0.0.1...v0.0.2) - 2026-12-29

### Added

- search by meaning, next to search by words, with a text model that runs inside Gheppio ([#7](https://github.com/aaaristo/gheppio/pull/7))
- a search by words can have 20 words instead of 10

### Fixed

- searches no longer fail in indexes above about 375 MB ([#7](https://github.com/aaaristo/gheppio/pull/7))
- replacing documents writes far fewer files

### Changed

- **the index format is new: create existing indexes again and send their documents again**

Search by meaning and the fix for large indexes were tested locally, not on a cloud yet.

### Other

- say that Gheppio is built on Rondine and Tantivy ([#6](https://github.com/aaaristo/gheppio/pull/6))

## [0.0.1](https://github.com/aaaristo/gheppio/releases/tag/v0.0.1) - 2026-12-29

First release. Tested locally only, not on a real cloud.

### Added

- create indexes with text, keyword and date fields; add, replace and delete documents
- search with words, phrases, prefixes, exclusions, fields and filters, ranked with BM25
- version numbers, so that a late change never replaces a newer one
- background merging and clean-up
