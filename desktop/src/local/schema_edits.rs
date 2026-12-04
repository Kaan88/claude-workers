use super::{schema::pointer, LocalDraft};
use serde_json::Value;

pub fn field_pointer(parent: &str, name: &str) -> String {
    pointer(parent, name)
}

impl LocalDraft {
    pub fn set_schema_field(&mut self, path: &str, value: Value) -> Result<(), String> {
        if let Some(provider) =
            path.strip_suffix("/settings/baseURL").filter(|p| p.starts_with("/providers/") && p.split('/').count() == 3)
        {
            let endpoint = value.as_str().ok_or("Enter an HTTP or HTTPS URL.")?;
            let provider = self.opencode_mut().pointer_mut(provider).ok_or("The provider was removed.")?;
            return super::change_provider_endpoint(provider, endpoint).map(|_| ());
        }
        let (parent, name) = field_parent(path)?;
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
        match self.opencode_mut().pointer_mut(parent) {
            Some(Value::Object(fields)) => {
                fields.shift_remove(&name);
            }
            Some(Value::Array(items)) => {
                let i = item_index(&name, items.len())?;
                items.remove(i);
            }
            _ => return Err("The parent field was removed.".into()),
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
