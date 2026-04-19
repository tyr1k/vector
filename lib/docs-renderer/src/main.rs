mod renderer;

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};
use clap::Parser;
use serde_json::{Map, Value};
use tempfile::Builder;
use tracing::{debug, info};
use tracing_subscriber::EnvFilter;
use vector_config::schema::parser::{
    component::ComponentSchema,
    query::{QueryableSchema, SchemaQuerier},
};
use vector_config_common::constants::{self, ComponentType};

use crate::renderer::{RenderData, SchemaRenderer};

#[derive(Debug, Parser)]
#[command(name = "docs-renderer")]
struct Cli {
    #[arg(value_name = "SCHEMA")]
    schema: PathBuf,

    #[arg(long, value_name = "DIR", default_value = "website/cue/reference")]
    output_root: PathBuf,

    #[arg(long, value_name = "BIN", default_value = "cue")]
    cue_bin: PathBuf,

    #[arg(long, default_value = "info")]
    log_level: String,
}

struct GeneratedDoc {
    friendly_name: String,
    config_map_path: Vec<String>,
    cue_relative_path: PathBuf,
    rendered: RenderData,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    init_tracing(&cli.log_level)?;

    let querier = SchemaQuerier::from_schema(&cli.schema).with_context(|| {
        format!(
            "Failed to create querier from schema file '{}'.",
            cli.schema.display()
        )
    })?;

    let docs = collect_component_docs(&querier)?;

    for doc in docs {
        import_generated_doc(&cli.cue_bin, &cli.output_root, doc)?;
    }

    Ok(())
}

fn init_tracing(log_level: &str) -> Result<()> {
    let filter = EnvFilter::try_from_default_env().or_else(|_| EnvFilter::try_new(log_level))?;

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .without_time()
        .try_init()
        .map_err(|e| anyhow::anyhow!("Failed to initialize tracing subscriber: {e}"))?;

    Ok(())
}

fn collect_component_docs(querier: &SchemaQuerier) -> Result<Vec<GeneratedDoc>> {
    let mut docs = Vec::new();

    for component_type in &[
        ComponentType::Source,
        ComponentType::Transform,
        ComponentType::Sink,
    ] {
        let base_component_schema = querier
            .query()
            .with_custom_attribute_kv(constants::DOCS_META_COMPONENT_BASE_TYPE, component_type)
            .run_single()
            .with_context(|| {
                format!(
                    "Failed to query base component schema for component type '{}'.",
                    component_type.as_str()
                )
            })?;

        let rendered_base = render_schema(querier, base_component_schema).with_context(|| {
            format!(
                "Failed to render the base component schema for component type '{}'.",
                component_type.as_str()
            )
        })?;

        docs.push(GeneratedDoc {
            friendly_name: format!("generated {} configuration", component_type.as_str()),
            config_map_path: vec![
                "generated".to_string(),
                "components".to_string(),
                format!("{}s", component_type.as_str()),
            ],
            cue_relative_path: PathBuf::from("components")
                .join("generated")
                .join(format!("{}s.cue", component_type.as_str())),
            rendered: normalize_root_configuration_schema(rendered_base),
        });

        let mut component_schemas = querier
            .query()
            .with_custom_attribute_kv(constants::DOCS_META_COMPONENT_TYPE, component_type)
            .run()
            .into_iter()
            .map(ComponentSchema::try_from)
            .collect::<std::result::Result<Vec<_>, _>>()
            .with_context(|| {
                format!(
                    "Failed to query component schemas for component type '{}'.",
                    component_type.as_str()
                )
            })?;

        component_schemas.sort_by(|left, right| left.component_name().cmp(right.component_name()));

        debug!(
            "Found {} component schema(s) for component type '{}'.",
            component_schemas.len(),
            component_type.as_str()
        );

        for component_schema in component_schemas {
            let component_name = component_schema.component_name().to_string();
            let rendered_component =
                render_schema(querier, component_schema).with_context(|| {
                    format!(
                        "Failed to render the '{}' component schema.",
                        component_name
                    )
                })?;

            docs.push(GeneratedDoc {
                friendly_name: format!(
                    "'{}' {} configuration",
                    component_name,
                    component_type.as_str()
                ),
                config_map_path: vec![
                    "generated".to_string(),
                    "components".to_string(),
                    format!("{}s", component_type.as_str()),
                    component_name.clone(),
                ],
                cue_relative_path: PathBuf::from("components")
                    .join(format!("{}s", component_type.as_str()))
                    .join("generated")
                    .join(format!("{component_name}.cue")),
                rendered: normalize_root_configuration_schema(rendered_component),
            });
        }
    }

    docs.sort_by(|left, right| left.cue_relative_path.cmp(&right.cue_relative_path));

    Ok(docs)
}

fn render_schema<T>(querier: &SchemaQuerier, schema: T) -> Result<RenderData>
where
    T: QueryableSchema,
{
    SchemaRenderer::new(querier, schema)
        .render()
        .map_err(anyhow::Error::from)
}

fn normalize_root_configuration_schema(rendered: RenderData) -> RenderData {
    let root = rendered.into_value();

    let maybe_options = if let serde_json::Value::Object(root_obj) = &root {
        if let Some(serde_json::Value::Object(type_obj)) = root_obj.get("type") {
            if let Some(serde_json::Value::Object(object_obj)) = type_obj.get("object") {
                if let Some(serde_json::Value::Object(options)) = object_obj.get("options") {
                    Some(options.clone())
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    match maybe_options {
        Some(options) => RenderData::from_value(serde_json::Value::Object(options)),
        None => RenderData::from_value(root),
    }
}

fn import_generated_doc(cue_bin: &Path, output_root: &Path, doc: GeneratedDoc) -> Result<()> {
    let payload = wrap_rendered_schema(&doc.config_map_path, doc.rendered)?;
    let output_path = output_root.join(&doc.cue_relative_path);

    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory '{}'.", parent.display()))?;
    }

    let mut temp_file = Builder::new()
        .suffix(".json")
        .tempfile()
        .context("Failed to create temporary JSON file.")?;
    serde_json::to_writer_pretty(temp_file.as_file_mut(), &payload)
        .context("Failed to write rendered JSON payload.")?;
    temp_file
        .as_file_mut()
        .write_all(b"\n")
        .context("Failed to finalize rendered JSON payload.")?;

    info!(
        "Importing {} to '{}'.",
        doc.friendly_name,
        output_path.display()
    );

    let status = Command::new(cue_bin)
        .arg("import")
        .arg("-f")
        .arg("-o")
        .arg(&output_path)
        .arg("-p")
        .arg("metadata")
        .arg("json:")
        .arg(temp_file.path())
        .status()
        .with_context(|| format!("Failed to execute cue binary '{}'.", cue_bin.display()))?;

    if !status.success() {
        bail!("cue import failed for '{}'.", output_path.display());
    }

    Ok(())
}

fn wrap_rendered_schema(config_map_path: &[String], rendered: RenderData) -> Result<Value> {
    let rendered = serde_json::to_value(rendered).context("Failed to serialize render data.")?;
    let mut root = Map::new();
    let mut cursor = &mut root;

    for segment in config_map_path {
        let entry = cursor
            .entry(segment.clone())
            .or_insert_with(|| Value::Object(Map::new()));

        cursor = entry
            .as_object_mut()
            .with_context(|| format!("Path segment '{}' does not point to an object.", segment))?;
    }

    cursor.insert("configuration".to_string(), rendered);

    Ok(Value::Object(root))
}
