use super::{schema::pointer, LocalDraft};
use serde_json::Value;

pub fn field_pointer(parent: &str, name: &str) -> String {
    pointer(parent, name)
}

impl LocalDraft {
    pub fn set_schema_field(&mut self, path: &str, value: Value) -> Result<(), String> {
        if let Some(provider) = path.strip_suffix("/settings/baseURL").filter(|p| provider_pointer(p)) {
            let endpoint = value.as_str().ok_or("Enter an HTTP or HTTPS URL.")?;
            let provider = self.opencode_mut().pointer_mut(provider).ok_or("The provider was removed.")?;
            return super::change_provider_endpoint(provider, endpoint).map(|_| ());
        }
        let (parent, name) = field_parent(path)?;
        let replaces_origin =
            path == "/providers" || parent == "/providers" || name == "settings" && provider_pointer(parent);
        let before = replaces_origin.then(|| serde_json::json!({"providers":self.opencode()["providers"]}));
        let current = self.opencode_mut().pointer_mut(parent).ok_or("The parent field was removed.")?;
        match current {
            Value::Object(fields) => {
                fields.insert(name, value);
            }
            Value::Array(items) => {
                let index = item_index(&name, items.len())?;
                items[index] = value;
            }
            _ => return Err("Choose an object or array to edit.".into()),
        }
        if let Some(before) = before {
            super::clear_changed_provider_origins(&before, self.opencode_mut());
        }
        Ok(())
    }

    pub fn add_schema_item(&mut self, path: &str, value: Value) -> Result<(), String> {
        let array =
            self.opencode_mut().pointer_mut(path).and_then(Value::as_array_mut).ok_or("The array was removed.")?;
        array.push(value);
        Ok(())
    }

    pub fn remove_schema_field(&mut self, path: &str) -> Result<(), String> {
        let (parent, name) = field_parent(path)?;
        let config = self.opencode_mut();
        match config.pointer_mut(parent) {
            Some(Value::Object(fields)) => {
                fields.shift_remove(&name);
            }
            Some(Value::Array(items)) => {
                let i = item_index(&name, items.len())?;
                items.remove(i);
            }
            _ => return Err("The parent field was removed.".into()),
        }
        if let Some(provider) = path
            .strip_suffix("/settings/baseURL")
            .or_else(|| path.strip_suffix("/settings"))
            .filter(|p| provider_pointer(p))
            .and_then(|pointer| config.pointer_mut(pointer))
        {
            super::clear_provider_credentials(provider);
        }
        Ok(())
    }

    pub fn move_schema_item(&mut self, path: &str, delta: isize) -> Result<(), String> {
        let (parent, name) = field_parent(path)?;
        let items =
            self.opencode_mut().pointer_mut(parent).and_then(Value::as_array_mut).ok_or("Choose an array item.")?;
        let from = item_index(&name, items.len())?;
        let to = from
            .checked_add_signed(delta)
            .filter(|i| *i < items.len())
            .ok_or("That item is already at the boundary.")?;
        items.swap(from, to);
        Ok(())
    }
}

fn provider_pointer(path: &str) -> bool {
    path.strip_prefix("/providers/").is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

fn field_parent(path: &str) -> Result<(&str, String), String> {
    let (parent, key) = path.rsplit_once('/').ok_or("Choose a configuration field.")?;
    let key = key.replace("~1", "/").replace("~0", "~");
    if ["__proto__", "constructor", "prototype"].contains(&key.as_str()) {
        return Err("Choose another field name.".into());
    }
    Ok((parent, key))
}

fn item_index(name: &str, len: usize) -> Result<usize, String> {
    name.parse::<usize>().ok().filter(|i| *i < len).ok_or_else(|| "The array item was removed.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replacing_or_removing_the_schema_endpoint_clears_provider_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let mut draft = LocalDraft::open(super::super::LocalPaths::for_home(dir.path(), dir.path())).unwrap();
        let provider = json!({
            "settings":{"baseURL":"https://fixture.example/v1","apiKey":"{env:FIXTURE_KEY}"},
            "headers":{"X-Custom":"fixture-secret"}
        });
        draft.opencode_mut()["providers"]["fixture"] = provider.clone();
        draft
            .set_schema_field(
                "/providers/fixture/settings",
                json!({
                    "baseURL":"http://127.0.0.1:18090/v1","apiKey":"{env:FIXTURE_KEY}"
                }),
            )
            .unwrap();
        let edited = &draft.opencode()["providers"]["fixture"];
        assert!(edited["settings"]["apiKey"].is_null());
        assert!(edited["headers"]["X-Custom"].is_null());
        draft.opencode_mut()["providers"]["fixture"] = provider;
        draft.remove_schema_field("/providers/fixture/settings/baseURL").unwrap();
        let edited = &draft.opencode()["providers"]["fixture"];
        assert!(edited["settings"]["apiKey"].is_null());
        assert!(edited["headers"]["X-Custom"].is_null());
    }
}
