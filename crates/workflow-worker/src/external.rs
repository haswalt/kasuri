//! Dispatch claimed network tasks from workspace, run objects and queue consumers.
use connector_sdk::{FailureCode, Outcome, Task};
use futures_util::future::{Either, select};
use serde_json::Value;
use std::time::Duration;
use worker::{Delay, Env};

pub(crate) async fn execute(task: &Task, env: &Env, workspace: &str) -> Outcome {
    if task.node.kind == connectors_ai_agent::KIND {
        return crate::ai_agent::execute(task, env, workspace).await;
    }
    if task.node.kind == connectors_mcp_client::KIND {
        return crate::mcp_client::execute(task, env, workspace).await;
    }
    if task.node.kind == connectors_sentry::KIND {
        return crate::sentry::execute(task, env, workspace).await;
    }
    if task.node.kind == connectors_email::SEND {
        return crate::email::send(task, env, workspace).await;
    }
    if task.node.kind != connectors_clairic::KIND {
        return crate::http::execute(task, env, workspace).await;
    }

    let prepared = match connectors_clairic::prepare(task) {
        Ok(prepared) => prepared,
        Err(failure) => return Outcome::Failed { failure },
    };
    let Ok(ai) = env.ai("AI") else {
        return Outcome::Failed {
            failure: connector_sdk::Failure::permanent(FailureCode::MissingBinding).with_detail(
                "",
                "Enable the Workers AI binding named AI on this Kasuri deployment to run Clairic.",
            ),
        };
    };
    let remaining = task.deadline_ms.saturating_sub(crate::now());
    if remaining == 0 {
        return connectors_clairic::failed(FailureCode::Timeout);
    }
    let inference = Box::pin(async {
        let media = crate::files::load_media(env, workspace, prepared.files()).await?;
        ai.run::<_, Value>(connectors_clairic::MODEL, prepared.request(&media))
            .await
            .map_err(|_| FailureCode::External)
    });
    let timeout = Box::pin(Delay::from(Duration::from_millis(remaining)));
    match select(inference, timeout).await {
        Either::Left((Ok(response), _)) => prepared.complete(response),
        Either::Left((Err(code), _)) => connectors_clairic::failed(code),
        Either::Right(_) => connectors_clairic::failed(FailureCode::Timeout),
    }
}
