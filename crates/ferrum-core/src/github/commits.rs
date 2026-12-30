use super::Api;
use crate::apps::App;
use crate::state::State;
use anyhow::Context;
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub repository: String,
    pub git_ref: String,
    pub sha: String,
    pub message: String,
    pub author: String,
}

#[derive(Deserialize)]
struct CommitRef {
    sha: String,
    commit: CommitDetail,
    author: Option<Login>,
}

#[derive(Deserialize)]
struct CommitDetail {
    message: String,
    author: Option<Signature>,
}

#[derive(Deserialize)]
struct Signature {
    name: String,
}

#[derive(Deserialize)]
struct Login {
    login: String,
}

pub async fn commit(
    api: &Api,
    state: &State,
    repository: &str,
    git_ref: &str,
) -> anyhow::Result<Head> {
    if !crate::apps::valid_repository(repository) {
        anyhow::bail!("The repository must be named owner/repo.");
    }
    if !crate::apps::valid_git_ref(git_ref) {
        anyhow::bail!("Choose a valid branch, tag or commit.");
    }
    let found: CommitRef = api
        .installed(state, super::owner_of(repository))
        .await?
        .get(
            format!("/repos/{repository}/commits/{git_ref}"),
            None::<&()>,
        )
        .await
        .with_context(|| not_found(git_ref, repository))?;
    Ok(Head {
        repository: repository.to_string(),
        git_ref: git_ref.to_string(),
        sha: found.sha,
        message: found
            .commit
            .message
            .lines()
            .next()
            .unwrap_or_default()
            .to_string(),
        author: found
            .author
            .map(|a| a.login)
            .or(found.commit.author.map(|a| a.name))
            .unwrap_or_default(),
    })
}

fn not_found(git_ref: &str, repository: &str) -> String {
    format!("GitHub has no branch, tag or commit {git_ref} in {repository}")
}

/// What a deploy of the app would build right now: its tag, or an explicit ref once, in its
/// repository under whatever name that has now.
pub async fn head_of(
    api: &Api,
    state: &State,
    app: &App,
    git_ref: Option<&str>,
) -> anyhow::Result<Head> {
    let git_ref = git_ref.unwrap_or(&app.git_ref);
    let repository = api.follow(state, app).await.map_err(|e| {
        if super::token::user_fixable(&e.to_string()) {
            return e;
        }
        e.context(not_found(git_ref, &app.repository))
    })?;
    commit(api, state, &repository.full_name, git_ref).await
}
