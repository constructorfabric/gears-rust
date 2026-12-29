# ToolKit OData

OData query building and parsing utilities used by Gears / ToolKit.

## Overview

The `cf-gears-toolkit-odata` crate provides:

- Query building (`QueryBuilder`)
- Filtering / pagination primitives
- Schema utilities (`Schema`, `FieldRef`)
- Page types (`Page`, `PageInfo`)
- Typed `$select`: `selectable_fields!` maps a list's public fields, and
  `Projection` (derived with `toolkit-odata-macros`) reads a subset of them from
  a local page or a partial JSON page. See the
  [Model Registry example](../../examples/toolkit/model-registry-select)

## Additional

This gear includes code from:

Project: odata-params
License: MIT
Copyright (c) 2024 Jenifer Champagne
Source: https://github.com/JenChampagne/odata-params

## License

Licensed under Apache-2.0.
