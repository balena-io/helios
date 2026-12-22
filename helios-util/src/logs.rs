use mahler::json::Operation;

/// Mask `value` if it is a variable, or every variable under it
///
/// Variables are the members of an `environment` object with no object
/// members. Their values are masked whatever their name, as any of them may
/// carry sensitive data, and their names are kept. A map entry that happens to be
/// named `environment`, e.g. a service, network or volume, has an object
/// member (its `config`), so its own members are left as is and traversal goes
/// on below it. Array items are visited under the key of the array.
fn mask_value(key: &str, is_variable: bool, value: &mut serde_json::Value) {
    let is_environment = key == "environment"
        && value
            .as_object()
            .is_some_and(|obj| !obj.values().any(serde_json::Value::is_object));
    match value {
        serde_json::Value::Object(obj) => {
            for (child_key, child) in obj {
                mask_value(child_key, is_environment, child)
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                mask_value(key, is_variable, item)
            }
        }
        _ if is_variable => *value = serde_json::Value::String("***".to_string()),
        _ => {}
    }
}

pub fn mask_sensitive_data(mut operation: Operation) -> Operation {
    let (path, value) = match operation {
        Operation::Create {
            ref mut value,
            ref path,
        } => (path, value),
        Operation::Update {
            ref mut value,
            ref path,
        } => (path, value),
        Operation::Delete { .. } => return operation,
    };

    // The path cannot tell an environment object from a map entry named
    // `environment`, so a value directly below any such key is masked
    let pointer = path.as_ref();
    let last = pointer.last();
    let parent = pointer.parent().and_then(|p| p.last());
    mask_value(
        last.as_ref().map(|t| t.encoded()).unwrap_or_default(),
        parent.is_some_and(|t| t.encoded() == "environment"),
        value,
    );

    operation
}

#[cfg(test)]
mod tests {
    use super::*;
    use mahler::json::{Path, Value};
    use serde_json::json;

    fn create_op(path: &'static str, value: Value) -> Operation {
        Operation::Create {
            path: Path::from_static(path),
            value,
        }
    }

    fn masked(op: Operation) -> Value {
        match mask_sensitive_data(op) {
            Operation::Create { value, .. } | Operation::Update { value, .. } => value,
            Operation::Delete { .. } => panic!("expected Create or Update"),
        }
    }

    fn update_op(path: &'static str, value: Value) -> Operation {
        Operation::Update {
            path: Path::from_static(path),
            value,
        }
    }

    #[test]
    fn masks_every_variable_in_environment_object() {
        let op = create_op(
            "/services/myapp",
            json!({
                "image": "registry.io/app:latest",
                "environment": {
                    "API_TOKEN": "secret123",
                    "DATABASE_PASSWORD": "hunter2",
                    "APP_NAME": "myapp"
                }
            }),
        );
        let result = mask_sensitive_data(op);
        let Operation::Create { value, .. } = result else {
            panic!("expected Create");
        };
        assert_eq!(value["environment"]["API_TOKEN"], "***");
        assert_eq!(value["environment"]["DATABASE_PASSWORD"], "***");
        assert_eq!(value["environment"]["APP_NAME"], "***");
    }

    #[test]
    fn masks_direct_environment_path_value() {
        let op = create_op("/services/myapp/environment/SECRET_KEY", json!("s3cr3t"));
        let result = mask_sensitive_data(op);
        let Operation::Create { value, .. } = result else {
            panic!("expected Create");
        };
        assert_eq!(value, json!("***"));
    }

    #[test]
    fn masks_nested_environment_in_deep_object() {
        let op = update_op(
            "/services",
            json!({
                "my-service": {
                    "environment": {
                        "AUTH_HEADER": "Bearer xyz",
                        "LOG_LEVEL": "debug"
                    }
                }
            }),
        );
        let result = mask_sensitive_data(op);
        let Operation::Update { value, .. } = result else {
            panic!("expected Update");
        };
        assert_eq!(value["my-service"]["environment"]["AUTH_HEADER"], "***");
        assert_eq!(value["my-service"]["environment"]["LOG_LEVEL"], "***");
    }

    #[test]
    fn masks_environment_objects_inside_arrays() {
        let value = masked(update_op(
            "/services",
            json!([
                { "config": { "environment": { "API_TOKEN": "t1", "PORT": "80" } } },
                [{ "environment": { "DB_PASSWORD": "p1" } }]
            ]),
        ));
        assert_eq!(value[0]["config"]["environment"]["API_TOKEN"], "***");
        assert_eq!(value[0]["config"]["environment"]["PORT"], "***");
        assert_eq!(value[1][0]["environment"]["DB_PASSWORD"], "***");

        let value = masked(create_op(
            "/apps/a1",
            json!({ "services": [{ "environment": { "SECRET": "s1" } }] }),
        ));
        assert_eq!(value["services"][0]["environment"]["SECRET"], "***");
    }

    #[test]
    fn delete_operations_pass_through() {
        let op = Operation::Delete {
            path: Path::from_static("/services/myapp/environment/SECRET_KEY"),
        };
        let result = mask_sensitive_data(op.clone());
        assert_eq!(result, op);
    }

    #[test]
    fn does_not_mask_non_environment_objects() {
        let op = create_op(
            "/services/app",
            json!({
                "labels": {
                    "API_TOKEN": "not_masked"
                }
            }),
        );
        let result = mask_sensitive_data(op);
        let Operation::Create { value, .. } = result else {
            panic!("expected Create");
        };
        assert_eq!(value["labels"]["API_TOKEN"], "not_masked");
    }

    #[test]
    fn service_named_environment_does_not_hide_its_environment() {
        let service = json!({
            "image": "registry.io/app:latest",
            "config": {
                "environment": {
                    "BALENA_API_KEY": "device-key",
                    "DATABASE_URL": "postgres://admin:s3cret@db/mydb",
                    "PORT": "8080"
                }
            }
        });
        let assert_masked = |env: &Value| {
            assert_eq!(env["BALENA_API_KEY"], "***");
            assert_eq!(env["DATABASE_URL"], "***");
            assert_eq!(env["PORT"], "***");
        };

        let value = masked(create_op("/services/environment", service.clone()));
        assert_eq!(value["image"], "registry.io/app:latest");
        assert_masked(&value["config"]["environment"]);

        let value = masked(update_op(
            "/services/environment/config",
            service["config"].clone(),
        ));
        assert_masked(&value["environment"]);

        // the root path, with the service nested at app and release level
        let value = masked(create_op(
            "",
            json!({ "apps": { "a1": { "releases": { "r1": {
                "services": { "environment": service },
                "networks": { "environment": { "oci_name": "a1_environment", "config": {} } },
                "volumes": { "environment": { "oci_name": "a1_environment", "config": {} } }
            } } } } }),
        ));
        let release = &value["apps"]["a1"]["releases"]["r1"];
        assert_eq!(
            release["networks"]["environment"]["oci_name"],
            "a1_environment"
        );
        assert_eq!(
            release["volumes"]["environment"]["oci_name"],
            "a1_environment"
        );
        let value = &release["services"]["environment"];
        assert_eq!(value["image"], "registry.io/app:latest");
        assert_masked(&value["config"]["environment"]);
    }
}
