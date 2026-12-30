# Design requirements record

`<project>/.konnect/requirements.json`, read by `get_design_requirements`,
replaced by `set_design_requirements` and checked by
`check_design_requirements` and `check_pcb_readiness`.

```json
{
  "rails": [
    { "id": "5v", "net": "+5V", "volts": 5.0, "source_ma": 500, "budget_ma": 200 }
  ],
  "components": [
    { "reference": "C1", "role": "decoupling", "max_volts": 16, "load_ma": 0 }
  ],
  "unconnected_pins": [
    { "reference": "U1", "pin": "3", "disposition": "NC per datasheet" }
  ],
  "requirements": [
    {
      "id": "r1",
      "statement": "U1 is decoupled within 3 mm",
      "subjects": ["U1", "C1"],
      "verdict": "pass",
      "evidence": {
        "subject_sha256": "<from get_design_requirements>",
        "files": [{ "path": "docs/u1.pdf", "sha256": "<hash of the file>" }]
      }
    }
  ]
}
```

A `net` may be written with or without KiCad's leading `/`. `verdict` is
`pass`, `fail` or `unresolved`; a `pass` counts only with evidence whose
`subject_sha256` matches the current statement and subjects and whose files are
unchanged.

The result is `FAIL` when any finding is an error, otherwise `INCOMPLETE` when
something is missing or stale, otherwise `PASS`.

## Limits

Ratings are compared only for the components listed in the record, against the
rails their pins sit on. The check does not read datasheets and does not infer
ratings from values or footprints.
