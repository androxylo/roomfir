// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Hand-authored JSON Schema (Draft 2020-12) emitters for `roomfir.xo_project/1` and
//! `roomfir.xo_state/1` (Step X0 decision: zero extra proc-macro deps, exact unit grammar).

use serde_json::{Value, json};

use crate::xover::schema::XO_MEASUREMENT_SCHEMA;
use crate::xover::{XO_PROJECT_SCHEMA, XO_STATE_SCHEMA};

/// Emit the JSON Schema for `project.yaml` (`roomfir.xo_project/1`).
pub fn xo_project_json_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://roomfir.local/schemas/xo_project.v1.json",
        "title": "roomfir Crossover Project (roomfir.xo_project/1)",
        "type": "object",
        "required": ["schema", "name", "created", "speaker", "drivers", "goals", "measurement"],
        "properties": {
            "schema": { "const": XO_PROJECT_SCHEMA },
            "name": { "type": "string", "minLength": 1 },
            "created": { "type": "string", "minLength": 1 },
            "description": { "type": ["string", "null"] },
            "sides": {
                "type": "array",
                "items": { "enum": ["left", "right"] },
                "uniqueItems": true
            },
            "active_state": {
                "type": "object",
                "additionalProperties": { "type": ["string", "null"] }
            },
            "champion_state": {
                "type": "object",
                "additionalProperties": { "type": ["string", "null"] }
            },
            "speaker": {
                "type": "object",
                "required": ["ways"],
                "properties": {
                    "ways": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 3,
                        "uniqueItems": true,
                        "items": { "type": "string", "minLength": 1 }
                    },
                    "cabinet": {
                        "type": ["object", "null"],
                        "required": ["type"],
                        "properties": {
                            "type": {
                                "enum": ["sealed", "vented", "open_baffle", "transmission_line", "passive_radiator", "horn", "custom"]
                            },
                            "volume_l": { "type": "number", "exclusiveMinimum": 0 },
                            "tuning_hz": { "type": "number", "exclusiveMinimum": 0 },
                            "baffle_w_mm": { "type": "number", "exclusiveMinimum": 0 },
                            "baffle_h_mm": { "type": "number", "exclusiveMinimum": 0 }
                        }
                    }
                }
            },
            "drivers": {
                "type": "object",
                "additionalProperties": {
                    "type": "object",
                    "required": ["model"],
                    "properties": {
                        "model": { "type": "string", "minLength": 1 },
                        "role": { "enum": ["woofer", "midrange", "tweeter", "fullrange", null] },
                        "library": { "type": ["string", "null"] },
                        "nominal_impedance_ohm": { "type": "number", "exclusiveMinimum": 0 },
                        "datasheet": {
                            "type": ["object", "null"],
                            "properties": {
                                "re_ohm": { "type": "number", "exclusiveMinimum": 0 },
                                "le_mh": { "type": "number", "minimum": 0 },
                                "fs_hz": { "type": "number", "exclusiveMinimum": 0 },
                                "qms": { "type": "number", "exclusiveMinimum": 0 },
                                "qes": { "type": "number", "exclusiveMinimum": 0 },
                                "qts": { "type": "number", "exclusiveMinimum": 0 },
                                "sensitivity_db": { "type": "number" }
                            }
                        },
                        "baffle_position_mm": {
                            "type": ["object", "null"],
                            "required": ["x", "y"],
                            "properties": {
                                "x": { "type": "number" },
                                "y": { "type": "number" }
                            }
                        },
                        "acoustic_depth_mm": { "type": "number" },
                        "units": {
                            "type": "object",
                            "additionalProperties": {
                                "type": "object",
                                "properties": {
                                    "serial": { "type": ["string", "null"] },
                                    "re_dmm_ohm": { "type": "number", "exclusiveMinimum": 0 },
                                    "notes": { "type": ["string", "null"] }
                                }
                            }
                        }
                    }
                }
            },
            "crossovers": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["id", "between", "target_hz"],
                    "properties": {
                        "id": { "type": "string", "minLength": 1 },
                        "between": {
                            "type": "array",
                            "minItems": 2,
                            "maxItems": 2,
                            "items": { "type": "string", "minLength": 1 }
                        },
                        "target_hz": { "type": "number", "exclusiveMinimum": 0 },
                        "tolerance_oct": { "type": "number", "exclusiveMinimum": 0 },
                        "alignment_intent": { "type": ["string", "null"] },
                        "min_null_depth_db": { "type": "number", "exclusiveMinimum": 0 }
                    }
                }
            },
            "goals": {
                "type": "object",
                "required": ["target"],
                "properties": {
                    "target": {
                        "type": "object",
                        "required": ["kind"],
                        "properties": {
                            "kind": { "enum": ["flat", "tilt", "curve_file"] },
                            "tilt_db_per_oct": { "type": "number" },
                            "curve_file": { "type": ["string", "null"] },
                            "ref_band_hz": {
                                "type": "array",
                                "minItems": 2,
                                "maxItems": 2,
                                "items": { "type": "number", "exclusiveMinimum": 0 }
                            }
                        }
                    },
                    "tolerance_db": { "type": "number", "exclusiveMinimum": 0 },
                    "priorities": {
                        "type": "array",
                        "items": {
                            "enum": ["null_depth", "on_axis_flatness", "distortion", "phase_tracking"]
                        }
                    },
                    "distortion_limits": { "type": ["object", "null"] },
                    "pair_match": { "type": ["object", "null"] }
                }
            },
            "band_plan": {
                "oneOf": [
                    { "const": "auto" },
                    {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["id", "name", "range_hz"],
                            "properties": {
                                "id": { "type": "string" },
                                "name": { "type": "string" },
                                "range_hz": {
                                    "type": "array",
                                    "minItems": 2,
                                    "maxItems": 2,
                                    "items": { "type": "number", "exclusiveMinimum": 0 }
                                },
                                "rationale": { "type": ["string", "null"] }
                            }
                        }
                    }
                ]
            },
            "measurement": {
                "type": "object",
                "properties": {
                    "reference_drive_vrms": { "type": "number", "exclusiveMinimum": 0 },
                    "timing_default": { "enum": ["none", "estimated", "acoustic"] },
                    "mic": { "type": ["string", "null"] },
                    "default_position": { "type": ["string", "null"] },
                    "positions": { "type": "object" },
                    "repeatability": { "type": "object" }
                }
            }
        }
    })
}

/// Emit the JSON Schema for `states/Sxxxx.yaml` (`roomfir.xo_state/1`).
pub fn xo_state_json_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://roomfir.local/schemas/xo_state.v1.json",
        "title": "roomfir Crossover State (roomfir.xo_state/1)",
        "type": "object",
        "required": ["schema", "id", "side", "title", "created", "kind", "ways"],
        "$defs": {
            "unitString": {
                "type": "string",
                "minLength": 2,
                "description": "SI-prefixed component value (e.g. 3.3R, 3R3, 0.82mH, 6.8uF, 6u8, 250V, 5%). Bare numbers are rejected."
            },
            "partSpec": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "R": { "$ref": "#/$defs/unitString" },
                    "L": { "$ref": "#/$defs/unitString" },
                    "C": { "$ref": "#/$defs/unitString" },
                    "measured": { "$ref": "#/$defs/unitString" },
                    "tolerance": { "$ref": "#/$defs/unitString" },
                    "esr": { "$ref": "#/$defs/unitString" },
                    "dcr": { "$ref": "#/$defs/unitString" },
                    "voltage": { "$ref": "#/$defs/unitString" },
                    "power_w": { "type": "number", "exclusiveMinimum": 0 },
                    "core": { "enum": ["air", "ferrite", "iron", "laminated"] },
                    "wire_awg": { "type": "number", "exclusiveMinimum": 0 },
                    "type": { "type": "string" },
                    "part": { "type": "string" },
                    "inventory_id": { "type": "string" },
                    "note": { "type": "string" },
                    "bypassed": { "enum": ["short", "open"] }
                }
            },
            "impedanceExpr": {
                "oneOf": [
                    { "$ref": "#/$defs/partSpec" },
                    {
                        "type": "object",
                        "required": ["series"],
                        "additionalProperties": false,
                        "properties": {
                            "series": {
                                "type": "array",
                                "minItems": 1,
                                "items": { "$ref": "#/$defs/impedanceExpr" }
                            }
                        }
                    },
                    {
                        "type": "object",
                        "required": ["parallel"],
                        "additionalProperties": false,
                        "properties": {
                            "parallel": {
                                "type": "array",
                                "minItems": 1,
                                "items": { "$ref": "#/$defs/impedanceExpr" }
                            }
                        }
                    }
                ]
            }
        },
        "properties": {
            "schema": { "const": XO_STATE_SCHEMA },
            "id": { "type": "string", "minLength": 1 },
            "side": { "enum": ["left", "right"] },
            "title": { "type": "string", "minLength": 1 },
            "parent": { "type": ["string", "null"] },
            "based_on": { "type": ["string", "null"] },
            "asymmetry_reason": { "type": ["string", "null"] },
            "rationale": { "type": ["string", "null"] },
            "created": { "type": "string", "minLength": 1 },
            "author": { "enum": ["mcp", "cli", "human"] },
            "tags": { "type": "array", "items": { "type": "string" } },
            "status": { "enum": ["active", "abandoned"] },
            "notes": { "type": ["string", "null"] },
            "change": {
                "type": ["object", "null"],
                "required": ["summary", "ops"],
                "properties": {
                    "summary": { "type": "string" },
                    "ops": { "type": "array" },
                    "hypothesis": { "type": ["string", "null"] },
                    "expected": { "type": "array" },
                    "batch_reason": { "type": ["string", "null"] }
                }
            },
            "kind": { "enum": ["passive", "active"] },
            "ways": {
                "type": "object",
                "minProperties": 1,
                "maxProperties": 3,
                "additionalProperties": {
                    "type": "object",
                    "required": ["driver", "network"],
                    "properties": {
                        "driver": { "type": "string", "minLength": 1 },
                        "polarity": { "enum": ["normal", "inverted"] },
                        "alignment_intent": { "type": ["string", "null"] },
                        "network": { "type": "array" }
                    }
                }
            }
        }
    })
}

/// Emit the JSON Schema for `measurements/Mxxxx/meta.yaml` (`roomfir.xo_measurement/1`).
pub fn xo_measurement_json_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://roomfir.local/schemas/xo_measurement.v1.json",
        "title": "roomfir Crossover Measurement Metadata (roomfir.xo_measurement/1)",
        "type": "object",
        "required": ["schema", "id", "side", "taken", "kind", "active_ways", "position", "source"],
        "properties": {
            "schema": { "const": XO_MEASUREMENT_SCHEMA },
            "id": { "type": "string", "minLength": 1 },
            "side": { "enum": ["left", "right"] },
            "state": { "type": ["string", "null"] },
            "session": { "type": ["string", "null"] },
            "taken": { "type": "string" },
            "kind": {
                "enum": [
                    "driver_solo", "pair_sum", "summed", "null_reverse",
                    "driver_naked", "naked_probe", "impedance", "distortion",
                    "nearfield", "port", "off_axis"
                ]
            },
            "active_ways": {
                "type": "array",
                "minItems": 1,
                "items": { "type": "string" }
            },
            "inactive_handling": { "enum": ["disconnected", "shorted"] },
            "polarity_override": {
                "type": "object",
                "additionalProperties": { "enum": ["normal", "inverted"] }
            },
            "effective_polarity": {
                "type": "object",
                "additionalProperties": { "enum": ["normal", "inverted"] }
            },
            "crossover": { "type": ["string", "null"] },
            "position": { "type": "string", "minLength": 1 },
            "mounting": { "enum": ["in_cabinet", "baffle", "bench", null] },
            "probe": {
                "type": ["object", "null"],
                "required": ["R"],
                "properties": {
                    "R": { "type": "string" },
                    "measured": { "type": ["string", "null"] }
                }
            },
            "source": {
                "type": "object",
                "required": ["file", "sha256", "original_name", "format"],
                "properties": {
                    "file": { "type": "string" },
                    "sha256": { "type": "string" },
                    "entry_index": { "type": ["integer", "null"] },
                    "original_name": { "type": "string" },
                    "format": { "type": "string" }
                }
            }
        }
    })
}
