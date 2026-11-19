//! Operator-driven Mythos chat. Only completed text exchanges enter the transcript.

use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use uuid::Uuid;

use crate::agent::{EventSink, RunOutcome, StopReason};
use crate::provider::{
    BridgeConfig, FinishReason, Message, MythosBridge, Provider, StreamEvent, ToolChoice, Usage,
};
use crate::session::{SavedMythosChat, SessionStatus, Store};

pub struct MythosChat {
    provider: MythosBridge,
    store: Store,
    id: String,
    model: String,
    messages: Vec<Message>,
    revision: i64,
}

impl MythosChat {
    pub fn create(config: BridgeConfig, store: Store) -> Result<Self> {
        let id = Uuid::new_v4().to_string();
        store
            .create_mythos_chat(&id, &config.model)
            .context("creating Mythos chat")?;
        Ok(Self::new(
            config,
            store,
            id,
            SavedMythosChat {
                messages: Vec::new(),
                revision: 0,
                checkpoint: None,
            },
        ))
    }

    pub fn resume(
        config: BridgeConfig,
        store: Store,
        id: String,
        saved_model: &str,
    ) -> Result<Self> {
        let saved = store
            .load_mythos_chat(&id)
            .context("loading Mythos chat")?
            .context("select a saved Mythos chat from `berserker sessions`")?;
        ensure!(
            config.model == saved_model,
            "resume this chat with `--model {saved_model}`"
        );
        ensure!(
            saved.messages.len().is_multiple_of(2)
                && saved.messages.iter().enumerate().all(|(i, msg)| {
                    msg.role
                        == if i.is_multiple_of(2) {
                            "user"
                        } else {
                            "assistant"
                        }
                        && msg.content.is_some()
                        && msg.tool_calls.is_none()
                        && msg.tool_call_id.is_none()
                }),
            "the saved Mythos chat transcript must contain completed text exchanges"
        );
        Ok(Self::new(config, store, id, saved))
    }

    fn new(config: BridgeConfig, store: Store, id: String, saved: SavedMythosChat) -> Self {
        let model = config.model.clone();
        let provider = MythosBridge::for_text_chat(config, saved.checkpoint, &saved.messages);
        provider.set_session_id(&id);
        Self {
            provider,
            store,
            id,
            model,
            messages: saved.messages,
            revision: saved.revision,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Keep the prior chat available under its own ID after clearing context.
    pub async fn reset(&mut self) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        self.store
            .create_mythos_chat(&id, &self.model)
            .context("creating a fresh Mythos chat")?;
        self.close().await;
        self.provider.set_session_id(&id);
        self.id = id;
        self.revision = 0;
        self.messages.clear();
        Ok(())
    }

    pub async fn turn(&mut self, input: &str, sink: &mut dyn EventSink) -> Result<RunOutcome> {
        ensure!(!input.trim().is_empty(), "enter a message for Mythos");
        ensure!(
            self.store.begin_mythos_chat_turn(&self.id, self.revision)?,
            "this chat changed elsewhere; reopen it with `berserker --mythos resume {}`",
            self.id
        );
        self.revision += 1;

        let user = Message::user(input);
        let mut request = self.messages.clone();
        request.push(user.clone());
        let mut events = self
            .provider
            .chat_stream(&request, &[], ToolChoice::None)
            .await?;
        let mut content = String::new();
        let mut usage = Usage::default();
        let mut cost_usd = None;
        let mut finish = None;
        let mut refusal = None;
        while let Some(event) = events.next().await {
            match event? {
                StreamEvent::Reasoning(text) => sink.on_reasoning(&text),
                StreamEvent::Content(text) => {
                    content.push_str(&text);
                    sink.on_content(&text);
                }
                StreamEvent::Cost {
                    spent_usd,
                    cap_usd,
                    warning_percent,
                } => {
                    cost_usd = Some(spent_usd);
                    if let Some((cap, percent)) = cap_usd.zip(warning_percent) {
                        sink.on_cost_warning(spent_usd, cap, percent);
                    }
                }
                StreamEvent::Refusal { category } => {
                    sink.on_refusal(&category);
                    refusal = Some(category);
                }
                StreamEvent::Usage(new_usage) => {
                    usage = new_usage;
                    sink.on_usage(&usage);
                }
                StreamEvent::Finish(reason) => finish = Some(reason),
                StreamEvent::ToolCallDelta { .. } => bail!("unexpected tool call in Mythos chat"),
            }
        }
        let (stop, status) = match finish.context("Mythos chat ended without a completion")? {
            FinishReason::CostCap => (StopReason::CostCap, SessionStatus::CostCap),
            FinishReason::ContentFilter => {
                refusal.get_or_insert_with(|| "unspecified".into());
                (StopReason::Refused, SessionStatus::Refused)
            }
            FinishReason::Stop | FinishReason::Length if refusal.is_none() => {
                (StopReason::Done, SessionStatus::Done)
            }
            FinishReason::Other(reason) if reason == "completed" && refusal.is_none() => {
                (StopReason::Done, SessionStatus::Done)
            }
            _ if refusal.is_some() => (StopReason::Refused, SessionStatus::Refused),
            reason => bail!("Mythos chat ended with {reason:?}"),
        };
        let exchange = (stop == StopReason::Done).then(|| [user, Message::assistant(&content)]);
        let checkpoint = self.provider.text_chat_checkpoint().await;
        ensure!(
            self.store.finish_mythos_chat_turn(
                &self.id,
                self.revision,
                status,
                exchange.as_ref().map(|pair| (pair, checkpoint)),
            )?,
            "this chat changed elsewhere; reopen it with `berserker --mythos resume {}`",
            self.id
        );
        self.revision += 1;
        if let Some(pair) = exchange {
            self.messages.extend(pair);
        }
        Ok(RunOutcome {
            final_text: content,
            steps: 0,
            stop,
            usage,
            cost_usd,
            refusal,
        })
    }

    pub async fn cancel(&self, sink: &mut dyn EventSink) {
        if let Some((spent, cap, percent)) = self.provider.close_text_chat().await {
            sink.on_cost_warning(spent, cap, percent);
        }
    }

    pub async fn close(&self) {
        self.provider.close_text_chat().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{ChatCheckpoint, SpendLedger};
    use tokio::sync::oneshot;

    const MODEL: &str = "fixture-model";

    struct Quiet;
    impl EventSink for Quiet {}

    fn fixture(store: &Store) -> BridgeConfig {
        let mut config = BridgeConfig::new(MODEL);
        config.workspace_id = Some("fixture-workspace".into());
        config.ledger = Some(SpendLedger::new(store.clone()));
        config.command = Some(vec![
            "python3".into(),
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake_bridge.py").into(),
        ]);
        config
    }

    #[tokio::test]
    async fn resumes_the_sdk_with_only_the_new_prompt_and_charge() {
        let store = Store::open_memory().unwrap();
        let mut chat = MythosChat::create(fixture(&store), store.clone()).unwrap();
        let id = chat.id().to_string();
        assert_eq!(
            chat.turn("first", &mut Quiet).await.unwrap().final_text,
            "hello"
        );
        chat.close().await;

        let mut resumed =
            MythosChat::resume(fixture(&store), store.clone(), id.clone(), MODEL).unwrap();
        assert_eq!(resumed.messages().len(), 2);
        let outcome = resumed.turn("second", &mut Quiet).await.unwrap();
        assert_eq!(outcome.final_text, "resumed:second");
        assert_eq!(outcome.cost_usd, Some(0.0001));
        assert_eq!(store.message_count(&id).unwrap(), 4);
        let charges = store.spend_rows(Some(&id), None).unwrap();
        assert_eq!(
            charges.iter().map(|row| row.cost_usd).collect::<Vec<_>>(),
            [0.0001, 0.0001]
        );
        resumed.close().await;
    }

    #[tokio::test]
    async fn missing_sdk_session_replays_the_committed_transcript() {
        let store = Store::open_memory().unwrap();
        let id = Uuid::new_v4().to_string();
        store.create_mythos_chat(&id, MODEL).unwrap();
        assert!(store.begin_mythos_chat_turn(&id, 0).unwrap());
        assert!(
            store
                .finish_mythos_chat_turn(
                    &id,
                    1,
                    SessionStatus::Done,
                    Some((
                        &[Message::user("first"), Message::assistant("answer")],
                        Some(ChatCheckpoint {
                            sdk_id: Uuid::new_v4(),
                            sdk_cost_usd: 1.0
                        }),
                    )),
                )
                .unwrap()
        );
        let mut chat = MythosChat::resume(fixture(&store), store.clone(), id, MODEL).unwrap();
        let outcome = chat.turn("follow-up", &mut Quiet).await.unwrap();
        assert_eq!(outcome.final_text, "replayed");
        assert_eq!(outcome.cost_usd, Some(0.0001));
        chat.close().await;
    }

    #[tokio::test]
    async fn cancellation_keeps_the_prior_exchange_and_records_reported_spend() {
        struct Partial(Option<oneshot::Sender<()>>);
        impl EventSink for Partial {
            fn on_content(&mut self, _: &str) {
                if let Some(ready) = self.0.take() {
                    let _ = ready.send(());
                }
            }
        }

        let store = Store::open_memory().unwrap();
        let mut chat = MythosChat::create(fixture(&store), store.clone()).unwrap();
        let id = chat.id().to_string();
        chat.turn("first", &mut Quiet).await.unwrap();
        let (send, received) = oneshot::channel();
        let mut sink = Partial(Some(send));
        tokio::select! {
            outcome = chat.turn("wait for interrupt", &mut sink) => panic!("turn unexpectedly finished: {:?}", outcome.err()),
            ready = tokio::time::timeout(std::time::Duration::from_secs(2), received) => { ready.unwrap().unwrap(); }
        }
        chat.cancel(&mut Quiet).await;
        let saved = store.load_mythos_chat(&id).unwrap().unwrap();
        assert!(saved.checkpoint.is_none());
        assert_eq!(
            saved.messages,
            [Message::user("first"), Message::assistant("hello")]
        );
        let charges = store.spend_rows(Some(&id), None).unwrap();
        assert_eq!(charges.len(), 2);
        let spent: f64 = charges.iter().map(|row| row.cost_usd).sum();
        assert!((spent - 0.02).abs() < 1e-9);
        assert_eq!(
            chat.turn("next", &mut Quiet).await.unwrap().final_text,
            "replayed"
        );
        chat.close().await;
    }

    #[tokio::test]
    async fn another_writer_cannot_continue_from_an_outdated_transcript() {
        let store = Store::open_memory().unwrap();
        let mut first = MythosChat::create(fixture(&store), store.clone()).unwrap();
        let id = first.id().to_string();
        let mut stale =
            MythosChat::resume(fixture(&store), store.clone(), id.clone(), MODEL).unwrap();
        first.turn("settled", &mut Quiet).await.unwrap();
        let error = stale.turn("unexpected", &mut Quiet).await.err().unwrap();
        assert!(error.to_string().contains("changed elsewhere"));
        assert_eq!(store.message_count(&id).unwrap(), 2);
        first.close().await;
    }
}
