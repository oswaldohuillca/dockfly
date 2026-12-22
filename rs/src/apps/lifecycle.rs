//! Stop, start, restart and remove (Go's `lifecycle.go`).

use anyhow::{Result, anyhow, bail};

use super::deploy::STOP_TIMEOUT;
use super::{Manager, no_docker, compose_project, volume_name};
use crate::docker::Docker;
use crate::store;

/// The Compose label that names a container's project.
const COMPOSE_PROJECT_LABEL: &str = "com.docker.compose.project";

impl Manager {
    fn docker_or_fail(&self, app: &store::App) -> Result<Docker> {
        self.docker_for(app).ok_or_else(|| anyhow!(no_docker(app)))
    }

    /// The container serving the app right now.
    async fn current(&self, app: &store::App) -> Result<String> {
        let Some(id) = app.current_deployment_id else { bail!("the app has not been deployed yet") };
        let d = self.cfg.store.get_app_deployment(id).await?.ok_or_else(|| anyhow!("not found"))?;
        Ok(d.container)
    }

    /// The app's containers: the current one or, with Compose, all of the project's.
    async fn containers(&self, dc: &Docker, app: &store::App) -> Result<Vec<String>> {
        let current = self.current(app).await?;
        if app.source == store::APP_SOURCE_COMPOSE {
            return Ok(project_containers(dc, app).await?);
        }
        Ok(vec![current])
    }

    /// The containers of an app's Compose project.
    pub(super) async fn project_containers(&self, app: &store::App) -> Result<Vec<String>> {
        Ok(project_containers(&self.docker_or_fail(app)?, app).await?)
    }

    /// Stops the app (it stays stopped even if Dockfly or the server restart) and stops routing
    /// its traffic.
    pub async fn stop(&self, app: &store::App) -> Result<()> {
        let _lock = self.lock_app(app.id).await;
        let dc = self.docker_or_fail(app)?;
        for name in self.containers(&dc, app).await? {
            dc.stop_container(&name, STOP_TIMEOUT).await?;
        }
        self.cfg.store.set_app_stopped(app.id, true).await?;
        self.apply().await
    }

    pub async fn start(&self, app: &store::App) -> Result<()> {
        let _lock = self.lock_app(app.id).await;
        let dc = self.docker_or_fail(app)?;
        for name in self.containers(&dc, app).await? {
            dc.start_container(&name).await?;
        }
        self.cfg.store.set_app_stopped(app.id, false).await?;
        self.apply().await
    }

    pub async fn restart(&self, app: &store::App) -> Result<()> {
        let _lock = self.lock_app(app.id).await;
        let dc = self.docker_or_fail(app)?;
        for name in self.containers(&dc, app).await? {
            dc.restart_container(&name, STOP_TIMEOUT).await?;
        }
        Ok(())
    }

    /// Deletes the app's containers and, with `remove_data`, its volumes (its data!). The
    /// database row is deleted by the API.
    pub async fn remove(&self, app: &store::App, remove_data: bool) -> Result<()> {
        let _lock = self.lock_app(app.id).await;
        if app.source == store::APP_SOURCE_COMPOSE {
            return self.remove_compose(app, remove_data).await;
        }
        // Docker is needed only once there is something to delete: an app that never ran goes
        // without one.
        let dc = self.docker_for(app);
        let need = || dc.as_ref().ok_or_else(|| anyhow!(no_docker(app)));
        for d in self.cfg.store.list_app_deployments(app.id, 1000).await? {
            if !d.container.is_empty()
                && let Err(e) = need()?.remove_container(&d.container).await
            {
                bail!("deleting {}: {e}", d.container);
            }
            if d.image.starts_with("dockfly/")
                && let Some(dc) = &dc
            {
                let _ = dc.remove_image(&d.image).await;
            }
        }
        if remove_data {
            for v in &app.volumes {
                if let Err(e) = need()?.remove_volume(&volume_name(app, v)).await {
                    bail!("deleting the volume {}: {e}", v.name);
                }
            }
        }
        Ok(())
    }
}

async fn project_containers(dc: &Docker, app: &store::App) -> Result<Vec<String>, crate::docker::Error> {
    dc.containers_with_label(&format!("{COMPOSE_PROJECT_LABEL}={}", compose_project(app))).await
}

/// Splits a command into arguments, honouring single and double quotes
/// (`npm run start -- --port 3000`, `sh -c 'echo hi'`).
pub fn split_command(s: &str) -> Result<Vec<String>, String> {
    let (mut args, mut cur, mut quote, mut in_arg) = (Vec::new(), String::new(), None, false);
    for c in s.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '\'' || c == '"' => (quote, in_arg) = (Some(c), true),
            None if c.is_whitespace() => {
                if in_arg {
                    args.push(std::mem::take(&mut cur));
                    in_arg = false;
                }
            }
            None => {
                cur.push(c);
                in_arg = true;
            }
        }
    }
    if quote.is_some() {
        return Err("the command has an unclosed quote".into());
    }
    if in_arg {
        args.push(cur);
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_command_like_go() {
        let cases: [(&str, &[&str]); 5] = [
            ("", &[]),
            ("npm start", &["npm", "start"]),
            (r#"sh -c 'echo "hello world"; exit 1'"#, &["sh", "-c", r#"echo "hello world"; exit 1"#]),
            ("node  server.js   --port=3000 ", &["node", "server.js", "--port=3000"]),
            (r#"echo """#, &["echo", ""]),
        ];
        for (input, want) in cases {
            assert_eq!(split_command(input).unwrap(), want, "{input}");
        }
        assert_eq!(split_command(r#"echo "unclosed"#).unwrap_err(), "the command has an unclosed quote");
    }
}
