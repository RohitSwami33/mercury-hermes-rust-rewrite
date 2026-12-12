use super::*;

impl Shared {
    pub(super) async fn rpc_machine_facts(&self, params: &Value) -> RpcResult {
        if params.as_object().is_none_or(|object| !object.is_empty()) {
            return Err(RpcError::invalid("machine.facts accepts no params"));
        }
        blocking(|| Ok(machine_facts())).await
    }

    pub(super) async fn rpc_project_facts(&self, params: &Value) -> RpcResult {
        if params.as_object().is_none_or(|object| object.keys().any(|key| !matches!(key.as_str(), "profile" | "cwd"))) {
            return Err(RpcError::invalid("project.facts accepts only profile and cwd"));
        }
        let _profile = optional_string(params, "profile")?;
        let named = optional_string(params, "cwd")?
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
            .map(PathBuf::from);
        let candidate = match named {
            Some(path) => path,
            None => self.library.selected_project().map_err(RpcError::internal)?.map(|project| project.path)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| self.library.root().to_path_buf())),
        };
        let facts = blocking(move || Ok(project_facts_for(&candidate))).await?;
        Ok(json!({"facts": facts}))
    }

}
