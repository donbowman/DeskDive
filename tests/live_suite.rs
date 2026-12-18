//! Opt-in live smoke tests. Never send the desktop, microphone or tool output from the host.
#[path = "../src/bench/live.rs"]
mod grounder;

use std::{process::Command, time::Duration};

use deskdive::{
    control::{Action, ResultMsg, Timings, Update},
    desktop::Receipt,
    models::{
        BrainEvent, BrainInput, Ctx, ModelBundle,
        routing::{RoutingConfig, build_models},
    },
};
use futures::{StreamExt, TryStreamExt, stream};
use tokio::time::Instant;

fn context() -> Ctx {
    Ctx {
        budget: None,
        execution_mode: Default::default(),
        command_origin: None,
        memory: Default::default(),
        session_id: uuid::Uuid::new_v4().to_string(),
        generation_id: 1,
        deadline: Instant::now() + Duration::from_secs(60),
        cancellation_token: Default::default(),
    }
}

fn models(profile: &str) -> ModelBundle {
    let config = RoutingConfig::from_toml_str(&format!(
        r#"
        [routing]
        speech = "disabled"
        brain = "cloud"
        motor = "direct"
        verify = "os"
        [profiles.cloud]
        {profile}"#
    ))
    .unwrap();
    build_models(&config).unwrap()
}

fn ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.
}

#[tokio::test]
#[ignore = "requires a live DeepSeek account"]
async fn deepseek_fast_and_reasoning_tool_round_trip() {
    for thinking in [false, true] {
        let models = models(&format!(
            "adapter='deepseek-chat'\nmodel='deepseek-chat'\nthinking={thinking}\nreasoning_effort='low'"
        ));
        let prompt = if thinking {
            "Call the wait tool exactly once with ms=1. After receiving its result, reply with just the word ready. Do not call any other tool."
        } else {
            "Reply with just the word ready. Do not call any tools."
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        tx.send(BrainInput::Text(prompt.into())).await.unwrap();
        let start = Instant::now();
        let mut output = models.brain.open(
            context(),
            stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed(),
        );
        let mut first_text = None;
        let mut text = String::new();
        let mut tool_ms = None;
        loop {
            match output
                .try_next()
                .await
                .unwrap()
                .expect("expected a finished turn")
            {
                BrainEvent::TextDelta(delta) => {
                    first_text.get_or_insert_with(|| ms(start));
                    text.push_str(&delta);
                }
                BrainEvent::Update {
                    envelope,
                    update: Update::Ready(Action::Wait(delay)),
                } => {
                    assert!(thinking && tool_ms.is_none());
                    assert_eq!(delay, Duration::from_millis(1));
                    tool_ms = Some(ms(start));
                    let started_at = Instant::now();
                    tokio::time::sleep(delay).await;
                    let result = ResultMsg::Executed {
                        receipt: Receipt {
                            observation_id: 0,
                            started_at,
                            completed_at: Instant::now(),
                        },
                        timings: Timings {
                            queued: Duration::ZERO,
                            grounding: None,
                            execution: started_at.elapsed(),
                        },
                        message: None,
                    };
                    tx.send(BrainInput::ToolResult {
                        command_id: envelope.command_id,
                        result,
                    })
                    .await
                    .unwrap();
                }
                BrainEvent::Finished => break,
                _ => panic!("Unexpected model action"),
            }
        }
        assert_eq!(tool_ms.is_some(), thinking);
        assert!(text.to_ascii_lowercase().contains("ready"));
        println!(
            "DeepSeek thinking={thinking} tool_ms={tool_ms:.2?} ttft_ms={:.2} total_ms={:.2}",
            first_text.unwrap(),
            ms(start)
        );
    }
}

#[tokio::test]
#[ignore = "requires a live Gemini account and ffmpeg with flite"]
async fn gemini_live_text_and_spoken_turns() {
    let models = models("adapter='gemini-live'\nmodel='gemini-4-live'");
    let speech = Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "flite=text=Please say the word ready and nothing else.:voice=slt",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-f",
            "s16le",
            "-",
        ])
        .output()
        .unwrap();
    assert!(speech.status.success() && !speech.stdout.is_empty());
    let pcm: Vec<i16> = speech
        .stdout
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| i16::from_le_bytes(*p))
        .collect();
    for spoken in [false, true] {
        let inputs = if spoken {
            pcm.chunks(1600)
                .map(|chunk| BrainInput::Audio(chunk.to_vec()))
                .collect()
        } else {
            vec![BrainInput::Text(
                "Say only the word ready. Do not use tools.".into(),
            )]
        };
        let start = Instant::now();
        // The Live adapter polls the input stream only after setupComplete.
        let input = stream::iter(inputs.into_iter().enumerate()).map(move |(i, input)| {
            if i == 0 {
                println!(
                    "models/gemini-4-live spoken={spoken} setup_ms={:.2}",
                    ms(start)
                );
            }
            input
        });
        let mut output = models.brain.open(context(), input.boxed());
        let mut first_audio = None;
        let mut samples = 0;
        let mut text = String::new();
        let mut finished = false;
        while let Some(event) = output.try_next().await.unwrap() {
            match event {
                BrainEvent::TextDelta(delta) => text.push_str(&delta),
                BrainEvent::Audio(chunk) => {
                    first_audio.get_or_insert_with(|| ms(start));
                    samples += chunk.len();
                }
                BrainEvent::Finished => finished = true,
                _ => panic!("Unexpected model action"),
            }
        }
        println!(
            "spoken={spoken} first_audio_ms={first_audio:.2?} total_ms={:.2} output_samples={samples} transcript_chars={}",
            ms(start),
            text.len()
        );
        assert!(finished && samples > 0 && text.to_ascii_lowercase().contains("ready"));
    }
}
