# Aggregations view

The console's result pane gets an **Aggregations** tab whenever a search response has
`aggregations`. A response with aggregations and no hits (`"size": 0`) opens on it; with hits, the
Table stays first and the tab is one click away. Nothing is added to the request.

## Research (what was reused)

- Charts: GPUI Kit's `BarChart`, `AreaChart`, `PieChart` (the same kit and palette
  `appearance::chart_tone` the Monitoring page uses). No chart code is hand-rolled.
- Parsing: `es_client::aggs`. The response does not name an aggregation's type (unless the request
  used `typed_keys`), so the kind is recognised from the shape (`buckets`, `value`, `values`,
  bare `doc_count`). Unrecognised shapes are skipped; the JSON tab still shows them.

## Behaviour

- Single-value metrics (`avg`, `cardinality`, ...) and multi-value ones (`stats`, `percentiles`)
  are figure tiles.
- A bucket aggregation is a card: chart, then a row per bucket with its value and share.
  Default shape: `terms` → horizontal bars, `date_histogram` → area, `histogram` → columns.
  The card's switch changes the shape (bar / line / pie) and, when buckets hold metric
  sub-aggregations, the measure (document count or that metric).
- Selecting a bucket that has sub-aggregations opens them below the list as cards of their own.
- Caps: 30 buckets for a ranking, 500 points for a series, 12 pie slices (the rest folded into
  "Other" for counts). The card says when the chart shows fewer than the response has.

## Not built

- Stacked or multi-series charts (a bucket's sub-buckets are opened one bucket at a time).
- Aggregations whose shape is not recognised (`geo_*`, `top_hits`, `sankey`-like data).
- Charts for `composite` paging (`after_key`).
- The rendering has been checked headless only, not in a real window.

## Scope note

PRD §1 rules out Kibana-style dashboards and Lens. This view has a fixed layout, is read-only and
only reflects the response the user asked for; it was added at the product owner's request.
