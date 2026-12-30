use super::Api;
use super::token::NOT_INSTALLED;
use crate::apps::{self, App};
use crate::state::State;
use anyhow::Context;
use serde::{Deserialize, Serialize};

const PER_PAGE: usize = 100;
const MAX_PAGES: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Repo {
    pub full_name: String,
    pub private: bool,
    pub default_branch: String,
    pub pushed_at: Option<String>,
}

/// The id outlives a rename; the name does not, and another repository may take it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Repository {
    pub id: i64,
    pub full_name: String,
}

#[derive(Deserialize)]
struct Page {
    total_count: usize,
    repositories: Vec<Repo>,
}

impl Api {
    /// Everything every connected App can read. An App with no installation yet contributes
    /// nothing; only when none is installed is that the answer.
    pub async fn repos(&self, state: &State) -> anyhow::Result<Vec<Repo>> {
        let connections = super::load_all(state).await?;
        if connections.is_empty() {
            anyhow::bail!(super::token::NOT_CONNECTED);
        }
        let mut found: Vec<Repo> = Vec::new();
        let mut installed_somewhere = false;
        for connection in &connections {
            match self.repos_of(state, &connection.account).await {
                Ok(repos) => {
                    installed_somewhere = true;
                    found.extend(repos);
                }
                Err(e) if e.to_string() == NOT_INSTALLED => {}
                Err(e) => return Err(e),
            }
        }
        if !installed_somewhere {
            anyhow::bail!(NOT_INSTALLED);
        }
        found.sort_by(|a, b| a.full_name.cmp(&b.full_name));
        Ok(found)
    }

    /// Asks GitHub what the app's repository is called now and saves the answer on the app. After
    /// a move to another account only that account's App may see it, so every App is asked.
    pub async fn follow(&self, state: &State, app: &App) -> anyhow::Result<Repository> {
        let route = match app.repository_id {
            Some(id) => format!("/repositories/{id}"),
            None => format!("/repos/{}", app.repository),
        };
        let owner = super::owner_of(&app.repository);
        let connections = super::load_all(state).await?;
        let mut found = self.repository_at(state, owner, &route).await;
        for other in connections.iter().map(|c| c.account.as_str()) {
            if found.is_ok() {
                break;
            }
            if let Ok(answer) = self.repository_at(state, other, &route).await {
                found = Ok(answer);
            }
        }
        let mut found = found?;

        let connected = |owner: &str| {
            connections
                .iter()
                .any(|c| c.account.eq_ignore_ascii_case(owner))
        };
        // A renamed account's App is known by the old account, so a name that still leads here stays.
        if !connected(super::owner_of(&found.full_name)) {
            let by_name = format!("/repos/{}", app.repository);
            let led_to = self.repository_at(state, owner, &by_name).await;
            if led_to.is_ok_and(|r| r.id == found.id) {
                found.full_name = app.repository.clone();
            }
        }
        apps::set_repository(state, app, &found).await?;
        Ok(found)
    }

    async fn repository_at(
        &self,
        state: &State,
        owner: &str,
        route: &str,
    ) -> anyhow::Result<Repository> {
        self.installed(state, owner)
            .await?
            .get(route, None::<&()>)
            .await
            .with_context(|| format!("asking github for {route}"))
    }

    /// An app GitHub gives no answer for keeps what it has.
    pub async fn follow_all(&self, state: &State) -> anyhow::Result<()> {
        for app in apps::list(state).await? {
            if let Err(e) = self.follow(state, &app).await {
                tracing::warn!(app = %app.slug, error = ?e, "following the app's repository");
            }
        }
        Ok(())
    }

    pub async fn repos_of(&self, state: &State, owner: &str) -> anyhow::Result<Vec<Repo>> {
        let client = self.installed(state, owner).await?;
        let mut found: Vec<Repo> = Vec::new();

        for page in 1..=MAX_PAGES {
            let route = format!("/installation/repositories?per_page={PER_PAGE}&page={page}");
            let batch: Page = client
                .get(&route, None::<&()>)
                .await
                .context("listing the repositories the app can see")?;

            let empty = batch.repositories.is_empty();
            found.extend(batch.repositories);
            if empty || found.len() >= batch.total_count {
                break;
            }
        }
        Ok(found)
    }
}
