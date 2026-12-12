// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! A 1.0 caller never sees a field that A2A 1.0.1 lacks.
//!
//! Each sample sets every field of the pinned proto. It is read into the
//! native types, shaped for a 1.0 caller, and must then encode with 1.0.1
//! fields only, as native JSON and as ProtoJSON. A field added by a later pin
//! fails here until `compat` strips it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use a2a::*;
use a2a_pb::protojson_conv::{self, ProtoJsonPayload};
use a2a_server::compat;
use prost::Message as _;
use prost_types::field_descriptor_proto::{Label, Type};
use prost_types::{DescriptorProto, FieldDescriptorProto, FileDescriptorSet};
use serde::Serialize;
use serde_json::{Map, Value, json};

const PACKAGE: &str = ".lf.a2a.v1.";

/// The messages and enums of one proto, by full name.
struct Schema {
    messages: HashMap<String, DescriptorProto>,
    enums: HashMap<String, Vec<String>>,
}

impl Schema {
    /// Compiles `file` in `dir` with the vendored protoc.
    fn compile(dir: &Path, file: &str) -> Schema {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let out = std::env::temp_dir().join(format!(
            "a2a-compat-{}-{}.binpb",
            std::process::id(),
            file.replace('/', "-")
        ));
        let status = Command::new(protoc_bin_vendored::protoc_bin_path().unwrap())
            .arg("--include_imports")
            .arg(format!("--descriptor_set_out={}", out.display()))
            .arg("-I")
            .arg(dir)
            .arg("-I")
            .arg(root.join("../a2a-pb/proto"))
            .arg("-I")
            .arg(protoc_bin_vendored::include_path().unwrap())
            .arg(file)
            .status()
            .unwrap();
        assert!(status.success(), "protoc failed on {file}");
        let bytes = std::fs::read(&out).unwrap();
        std::fs::remove_file(&out).unwrap();
        let mut schema = Schema {
            messages: HashMap::new(),
            enums: HashMap::new(),
        };
        for file in FileDescriptorSet::decode(bytes.as_slice()).unwrap().file {
            let scope = format!(".{}.", file.package());
            for message in file.message_type {
                schema.add(&scope, message);
            }
            for e in file.enum_type {
                let values = e.value.iter().map(|v| v.name().to_owned()).collect();
                schema.enums.insert(format!("{scope}{}", e.name()), values);
            }
        }
        schema
    }

    fn add(&mut self, scope: &str, message: DescriptorProto) {
        let name = format!("{scope}{}", message.name());
        for nested in &message.nested_type {
            self.add(&format!("{name}."), nested.clone());
        }
        for e in &message.enum_type {
            let values = e.value.iter().map(|v| v.name().to_owned()).collect();
            self.enums.insert(format!("{name}.{}", e.name()), values);
        }
        self.messages.insert(name, message);
    }

    fn message(&self, name: &str) -> &DescriptorProto {
        self.messages
            .get(name)
            .unwrap_or_else(|| panic!("no message {name}"))
    }

    /// A ProtoJSON `name` with every field set. A oneof sets its member
    /// `choice` modulo its size, so choices 0 to 5 cover every member.
    fn sample(&self, name: &str, choice: usize) -> Value {
        let message = self.message(name);
        let mut chosen: HashMap<i32, usize> = HashMap::new();
        let mut object = Map::new();
        for field in &message.field {
            if let Some(oneof) = field.oneof_index.filter(|_| !field.proto3_optional()) {
                let members = message
                    .field
                    .iter()
                    .filter(|f| f.oneof_index == Some(oneof) && !f.proto3_optional())
                    .count();
                let index = chosen.entry(oneof).or_insert(0);
                *index += 1;
                if *index - 1 != choice % members {
                    continue;
                }
            }
            object.insert(field.json_name().to_owned(), self.field(field, choice));
        }
        Value::Object(object)
    }

    fn field(&self, field: &FieldDescriptorProto, choice: usize) -> Value {
        if field.label() != Label::Repeated {
            return self.single(field, choice);
        }
        let entry = (field.r#type() == Type::Message)
            .then(|| self.message(field.type_name()))
            .filter(|m| m.options.as_ref().is_some_and(|o| o.map_entry()));
        match entry {
            Some(entry) => json!({"k": self.single(&entry.field[1], choice)}),
            None => json!([self.single(field, choice)]),
        }
    }

    fn single(&self, field: &FieldDescriptorProto, choice: usize) -> Value {
        match field.r#type() {
            Type::String => json!("x"),
            Type::Bytes => json!("eA=="),
            Type::Bool => json!(true),
            Type::Double | Type::Float => json!(1.5),
            Type::Int64 | Type::Uint64 | Type::Sint64 | Type::Fixed64 | Type::Sfixed64 => {
                json!("2")
            }
            Type::Enum => {
                let values = &self.enums[field.type_name()];
                json!(values[1.min(values.len() - 1)])
            }
            Type::Message => match field.type_name() {
                ".google.protobuf.Timestamp" => json!("2001-02-03T04:05:06Z"),
                ".google.protobuf.Struct" => json!({"k": "v"}),
                ".google.protobuf.Value" => json!("v"),
                name => self.sample(name, choice),
            },
            _ => json!(2),
        }
    }

    /// The paths in `value` that `name` does not define.
    fn unknown(&self, name: &str, value: &Value, path: &str, found: &mut Vec<String>) {
        let Value::Object(object) = value else {
            return;
        };
        let message = self.message(name);
        for (key, item) in object {
            let path = format!("{path}.{key}");
            let Some(field) = message.field.iter().find(|f| f.json_name() == key) else {
                found.push(path);
                continue;
            };
            let type_name = field.type_name();
            if field.r#type() != Type::Message || type_name.starts_with(".google.") {
                continue;
            }
            let entry = self.message(type_name);
            let items: Vec<&Value> = match item {
                Value::Array(items) => items.iter().collect(),
                Value::Object(map) if entry.options.as_ref().is_some_and(|o| o.map_entry()) => {
                    map.values().collect()
                }
                other => vec![other],
            };
            let item_type = match entry.options.as_ref().is_some_and(|o| o.map_entry()) {
                true => entry.field[1].type_name(),
                false => type_name,
            };
            if item_type.starts_with(PACKAGE) {
                for item in items {
                    self.unknown(item_type, item, &path, found);
                }
            }
        }
    }
}

/// The 1.0.1 and the pinned protos, compiled once.
fn schemas() -> &'static (Schema, Schema) {
    static SCHEMAS: OnceLock<(Schema, Schema)> = OnceLock::new();
    SCHEMAS.get_or_init(|| {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let v1_0_1 = Schema::compile(&root.join("tests/data"), "a2a-v1.0.1.proto");
        let pinned = Schema::compile(&root.join("../a2a-pb/proto"), "a2a.proto");
        (v1_0_1, pinned)
    })
}

/// Reads every sample of `name` as `T` and checks what a 1.0 caller gets
/// back, `shape` giving `None` when it gets nothing.
fn check<T: ProtoJsonPayload + Serialize>(
    (v1_0_1, pinned): &(Schema, Schema),
    name: &str,
    shape: impl Fn(T) -> Option<T>,
) -> usize {
    let full = format!("{PACKAGE}{name}");
    let mut checked = 0;
    for choice in 0..6 {
        let sample = pinned.sample(&full, choice);
        let native: T = protojson_conv::from_value(sample.clone())
            .unwrap_or_else(|e| panic!("{name} sample {choice} does not read: {e}\n{sample:#}"));
        let Some(shaped) = shape(native) else {
            continue;
        };
        let mut found = Vec::new();
        let encoded = serde_json::to_value(&shaped).unwrap();
        v1_0_1.unknown(&full, &encoded, name, &mut found);
        let encoded = protojson_conv::to_value(&shaped).unwrap();
        v1_0_1.unknown(&full, &encoded, name, &mut found);
        assert!(
            found.is_empty(),
            "a 1.0 caller gets fields 1.0.1 lacks: {found:?}"
        );
        checked += 1;
    }
    checked
}

const V1_0: A2AVersion = A2AVersion::V1_0;

#[test]
fn a_1_0_caller_gets_only_1_0_1_fields() {
    let schemas = schemas();
    check(schemas, "Task", |task: Task| Some(compat::task(task, V1_0)));
    check(schemas, "SendMessageResponse", |r| {
        Some(compat::send_message_response(r, V1_0))
    });
    check(schemas, "ListTasksResponse", |r| {
        Some(compat::list_tasks_response(r, V1_0))
    });
    check(schemas, "TaskPushNotificationConfig", |c| {
        Some(compat::push_config(c, V1_0))
    });
    check(schemas, "ListTaskPushNotificationConfigsResponse", |r| {
        Some(compat::push_configs_response(r, V1_0))
    });
    // Task, Message, StatusUpdate and ArtifactUpdate reach a 1.0 caller; the
    // other members are 1.1 events and do not.
    let events = check(schemas, "StreamResponse", |e| compat::event(e, V1_0));
    assert_eq!(events, 4);
    let webhooks = check(schemas, "StreamResponse", |e| compat::push_event(e, V1_0));
    assert_eq!(webhooks, 4);
}

/// The samples do carry the 1.1 fields, so the check above has teeth.
#[test]
fn an_unshaped_sample_has_fields_1_0_1_lacks() {
    let (v1_0_1, pinned) = schemas();
    let full = format!("{PACKAGE}Task");
    let task: Task = protojson_conv::from_value(pinned.sample(&full, 0)).unwrap();
    let mut found = Vec::new();
    v1_0_1.unknown(
        &full,
        &serde_json::to_value(&task).unwrap(),
        "Task",
        &mut found,
    );
    found.sort();
    let expected = [
        "Task.artifacts.endGeneration",
        "Task.artifacts.role",
        "Task.artifacts.startGeneration",
        "Task.artifacts.updatedAt",
        "Task.createdAt",
        "Task.generation",
        "Task.timeline",
        "Task.updatedAt",
    ];
    assert_eq!(found, expected);
}
