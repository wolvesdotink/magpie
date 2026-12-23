//! A loaded language model plus the llama.cpp context it generates with.
//!
//! Creating a context and evaluating the system prompt used to happen on
//! every call. Both are now kept between calls:
//!
//! - One context lives as long as the model.
//! - Evaluated system prompts stay in their own llama.cpp sequence and are
//!   copied (metadata only) into a scratch sequence for each request.
//!
//! Self-correction mostly repeats its input, so it also drafts upcoming
//! tokens from the input text and checks them in one batch. Every kept token is
//! the one the model rates highest. Batch sizes affect rounding inside
//! llama.cpp, so two nearly tied words can still come out differently than
//! they would one token at a time.
//!
//! Qwen3.5 has recurrent layers, whose state cannot be rewound to an earlier
//! position. Undoing a rejected draft therefore restores a copied sequence
//! instead of trimming the current one.

use std::num::NonZeroU32;
use std::sync::Arc;

use llama_cpp_2::context::params::LlamaContextParams;
use llama_cpp_2::context::LlamaContext;
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
#[allow(deprecated)]
use llama_cpp_2::model::Special;
use llama_cpp_2::model::{AddBos, LlamaModel};
use llama_cpp_2::token::LlamaToken;

use crate::constants;
use crate::correction::{CorrectionError, Result};
use crate::transcription::backend::CancellationToken;

const N_CTX: usize = 4096;
const N_BATCH: usize = 512;

/// Cached system prompts. Two covers a dictation that is corrected and then
/// translated without the prompts evicting each other.
const PREFIX_SLOTS: usize = 2;
const WORK_SEQ: i32 = PREFIX_SLOTS as i32;
const CHECKPOINT_SEQ: i32 = WORK_SEQ + 1;
const N_SEQ: u32 = PREFIX_SLOTS as u32 + 2;

const DRAFT_MIN: usize = 4;
const DRAFT_MAX: usize = 16;

pub struct Request<'a> {
    /// Text up to and including the user-turn opening. Identical between
    /// calls with the same instructions, which is what makes it cacheable.
    pub prefix: &'a str,
    /// The rest of the prompt.
    pub body: &'a str,
    /// Text the output is expected to repeat, used to draft tokens.
    pub draft_source: Option<&'a str>,
    pub max_new_tokens: usize,
}

pub struct LanguageModel {
    // Declared before `model`: fields drop in order and the context must go
    // before the weights it points into.
    session: Option<Session>,
    model: Arc<LlamaModel>,
    thinking: bool,
}

// SAFETY: a llama.cpp context is not tied to the thread that created it, it
// only must not be used from two threads at once. Every use goes through
// `&mut self`.
unsafe impl Send for LanguageModel {}

struct Session {
    ctx: LlamaContext<'static>,
    prefixes: [Option<Prefix>; PREFIX_SLOTS],
    clock: u64,
}

struct Prefix {
    tokens: Vec<LlamaToken>,
    last_used: u64,
}

fn failed<E: std::fmt::Display>(what: &'static str) -> impl FnOnce(E) -> CorrectionError {
    move |e| CorrectionError::Inference(format!("{what}: {e}"))
}

fn cancelled() -> CorrectionError {
    CorrectionError::Inference("Text generation cancelled".into())
}

impl LanguageModel {
    pub fn new(model: LlamaModel) -> Self {
        // On a thinking model "<think>" is one special token. Elsewhere it
        // splits into several text tokens.
        let thinking =
            matches!(model.str_to_token("<think>", AddBos::Never), Ok(t) if t.len() == 1);
        Self {
            session: None,
            model: Arc::new(model),
            thinking,
        }
    }

    pub fn is_thinking_model(&self) -> bool {
        self.thinking
    }

    pub fn count_tokens(&self, text: &str) -> usize {
        self.model
            .str_to_token(text, AddBos::Never)
            .map_or(0, |t| t.len())
    }

    /// Create the context and evaluate `prefix` ahead of the first request.
    pub fn warm_up(&mut self, backend: &LlamaBackend, prefix: &str) -> Result<()> {
        let tokens = self.tokenize(prefix, AddBos::Always)?;
        let result = self
            .session(backend)
            .and_then(|s| s.load_prefix(&tokens, 0, &CancellationToken::new()));
        if result.is_err() {
            self.session = None;
        }
        result.map(|_| ())
    }

    pub fn generate(
        &mut self,
        backend: &LlamaBackend,
        request: &Request<'_>,
        cancel: &CancellationToken,
    ) -> Result<String> {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let prefix = self.tokenize(request.prefix, AddBos::Always)?;
        let body = self.tokenize(request.body, AddBos::Never)?;
        let source = match request.draft_source {
            Some(text) => self.tokenize(text, AddBos::Never)?,
            None => Vec::new(),
        };
        if prefix.len() + body.len() + request.max_new_tokens > N_CTX {
            return Err(CorrectionError::Inference(
                "Text exceeds the model context budget".into(),
            ));
        }

        let model = Arc::clone(&self.model);
        let result = self.session(backend).and_then(|session| {
            session.run(
                &model,
                &prefix,
                &body,
                source,
                request.max_new_tokens,
                cancel,
            )
        });
        // A failed decode can leave sequences half written. Start over with a
        // clean context next time. Cancelling is not a failure: `run` clears
        // the scratch sequences before using them.
        if result.is_err() && !cancel.is_cancelled() {
            self.session = None;
        }
        result
    }

    fn tokenize(&self, text: &str, bos: AddBos) -> Result<Vec<LlamaToken>> {
        self.model
            .str_to_token(text, bos)
            .map_err(failed("tokenize prompt"))
    }

    fn session(&mut self, backend: &LlamaBackend) -> Result<&mut Session> {
        if self.session.is_none() {
            let threads = constants::llm_threads();
            let params = LlamaContextParams::default()
                .with_n_ctx(NonZeroU32::new(N_CTX as u32))
                .with_n_batch(N_BATCH as u32)
                .with_n_seq_max(N_SEQ)
                // Sequences share one pool of cells. Without this llama.cpp
                // splits the context evenly between them.
                .with_kv_unified(true)
                .with_n_threads(threads)
                .with_n_threads_batch(threads);
            // SAFETY: the reference points into the `Arc` allocation held by
            // `self.model`, which is never replaced and drops after
            // `self.session`. `Session` never leaves this struct.
            let model: &'static LlamaModel = unsafe { &*Arc::as_ptr(&self.model) };
            let ctx = model
                .new_context(backend, params)
                .map_err(failed("create LLM context"))?;
            self.session = Some(Session {
                ctx,
                prefixes: [None, None],
                clock: 0,
            });
        }
        Ok(self.session.as_mut().expect("session was just created"))
    }
}

impl Session {
    fn clear(&mut self, seq: i32) -> Result<()> {
        self.ctx
            .clear_kv_cache_seq(Some(seq as u32), None, None)
            .map_err(failed("clear sequence"))?;
        Ok(())
    }

    /// Replace `to` with a copy of `from`.
    fn copy(&mut self, from: i32, to: i32) -> Result<()> {
        self.clear(to)?;
        self.ctx
            .copy_kv_cache_seq(from, to, None, None)
            .map_err(failed("copy sequence"))
    }

    /// Return the slot holding `tokens`, evaluating them first if needed.
    /// `reserve` is how many further cells the request will use.
    fn load_prefix(
        &mut self,
        tokens: &[LlamaToken],
        reserve: usize,
        cancel: &CancellationToken,
    ) -> Result<i32> {
        self.clock += 1;
        let cached = self
            .prefixes
            .iter()
            .position(|p| p.as_ref().is_some_and(|p| p.tokens == tokens));
        let slot = cached.unwrap_or_else(|| {
            (0..PREFIX_SLOTS)
                .min_by_key(|&i| self.prefixes[i].as_ref().map_or(0, |p| p.last_used))
                .expect("there is at least one prefix slot")
        });

        // The slots share the context with this request, so make room.
        for other in (0..PREFIX_SLOTS).filter(|&i| i != slot) {
            let used = self.prefixes[other].as_ref().map_or(0, |p| p.tokens.len());
            if used > 0 && used + tokens.len() + reserve > N_CTX {
                self.prefixes[other] = None;
                self.clear(other as i32)?;
            }
        }

        if cached.is_none() {
            self.prefixes[slot] = None;
            self.clear(slot as i32)?;
            self.decode_prompt(tokens, 0, slot as i32, cancel)?;
            self.prefixes[slot] = Some(Prefix {
                tokens: tokens.to_vec(),
                last_used: 0,
            });
        }
        if let Some(prefix) = self.prefixes[slot].as_mut() {
            prefix.last_used = self.clock;
        }
        Ok(slot as i32)
    }

    /// Evaluate `tokens` and return the batch index holding the last logits.
    fn decode_prompt(
        &mut self,
        tokens: &[LlamaToken],
        start: usize,
        seq: i32,
        cancel: &CancellationToken,
    ) -> Result<i32> {
        let mut batch = LlamaBatch::new(N_BATCH, 1);
        for (n, chunk) in tokens.chunks(N_BATCH).enumerate() {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            batch.clear();
            let offset = n * N_BATCH;
            for (i, &token) in chunk.iter().enumerate() {
                let last = offset + i + 1 == tokens.len();
                batch
                    .add(token, (start + offset + i) as i32, &[seq], last)
                    .map_err(failed("add token to batch"))?;
            }
            self.ctx
                .decode(&mut batch)
                .map_err(failed("decode prompt"))?;
        }
        Ok(batch.n_tokens() - 1)
    }

    fn run(
        &mut self,
        model: &LlamaModel,
        prefix: &[LlamaToken],
        body: &[LlamaToken],
        source: Vec<LlamaToken>,
        max_new_tokens: usize,
        cancel: &CancellationToken,
    ) -> Result<String> {
        self.clear(WORK_SEQ)?;
        self.clear(CHECKPOINT_SEQ)?;
        let slot = self.load_prefix(prefix, body.len() + max_new_tokens + DRAFT_MAX, cancel)?;
        self.copy(slot, WORK_SEQ)?;
        let logits = self.decode_prompt(body, prefix.len(), WORK_SEQ, cancel)?;

        let mut next = argmax(self.ctx.get_logits_ith(logits));
        let mut position = prefix.len() + body.len();
        let mut drafter = Drafter::new(source);
        let mut output: Vec<LlamaToken> = Vec::new();
        // Chosen tokens the scratch sequence has not evaluated yet.
        let mut pending: Vec<LlamaToken> = Vec::new();
        let mut batch = LlamaBatch::new(N_BATCH, 1);

        loop {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            if model.is_eog_token(next) {
                break;
            }
            if output.len() >= max_new_tokens {
                return Err(CorrectionError::Inference(
                    "Text generation reached its output limit".into(),
                ));
            }
            output.push(next);
            pending.push(next);

            let draft = drafter.draft(&output, max_new_tokens - output.len());
            if !draft.is_empty() {
                self.copy(WORK_SEQ, CHECKPOINT_SEQ)?;
            }

            batch.clear();
            for (i, &token) in pending.iter().chain(&draft).enumerate() {
                batch
                    .add(
                        token,
                        (position + i) as i32,
                        &[WORK_SEQ],
                        i + 1 >= pending.len(),
                    )
                    .map_err(failed("add generated token to batch"))?;
            }
            self.ctx
                .decode(&mut batch)
                .map_err(failed("decode generated token"))?;

            // Logits at `base + n` predict the token after the first n drafts.
            let base = pending.len() - 1;
            let mut accepted = 0;
            next = argmax(self.ctx.get_logits_ith(base as i32));
            while accepted < draft.len() && next == draft[accepted] {
                output.push(next);
                accepted += 1;
                next = argmax(self.ctx.get_logits_ith((base + accepted) as i32));
            }
            drafter.record(accepted, draft.len());

            if accepted == draft.len() {
                position += pending.len() + accepted;
                pending.clear();
            } else {
                // Go back to before this batch. The accepted tokens are
                // evaluated again together with the next one.
                self.copy(CHECKPOINT_SEQ, WORK_SEQ)?;
                pending.extend_from_slice(&draft[..accepted]);
            }
        }

        let mut bytes = Vec::new();
        for token in output {
            #[allow(deprecated)]
            let piece = model
                .token_to_bytes(token, Special::Plaintext)
                .map_err(failed("decode generated token bytes"))?;
            bytes.extend_from_slice(&piece);
        }
        String::from_utf8(bytes).map_err(failed("decode generated UTF-8"))
    }
}

fn argmax(logits: &[f32]) -> LlamaToken {
    let mut best = 0;
    let mut best_value = f32::NEG_INFINITY;
    for (i, &value) in logits.iter().enumerate() {
        if value > best_value {
            best = i;
            best_value = value;
        }
    }
    LlamaToken(best as i32)
}

/// Guesses upcoming tokens by finding the latest output in the source text
/// and proposing what follows it there.
struct Drafter {
    source: Vec<LlamaToken>,
    cursor: usize,
    len: usize,
}

impl Drafter {
    fn new(source: Vec<LlamaToken>) -> Self {
        Self {
            source,
            cursor: 0,
            len: DRAFT_MIN,
        }
    }

    fn draft(&mut self, output: &[LlamaToken], budget: usize) -> Vec<LlamaToken> {
        for n in (1..=3.min(output.len())).rev() {
            let tail = &output[output.len() - n..];
            let ends = |from: usize| {
                (from..self.source.len()).find(|&end| {
                    let end = end + 1;
                    end >= n && &self.source[end - n..end] == tail
                })
            };
            // Look ahead of the last match first, so a repeated word does not
            // send the draft back to its first occurrence. A lone token is
            // too weak a match to jump backwards for.
            let found = ends(self.cursor).or_else(|| if n > 1 { ends(0) } else { None });
            if let Some(end) = found {
                self.cursor = end;
                let start = end + 1;
                let stop = self.source.len().min(start + self.len.min(budget));
                return self.source[start..stop].to_vec();
            }
        }
        Vec::new()
    }

    fn record(&mut self, accepted: usize, drafted: usize) {
        if drafted == 0 {
            return;
        }
        self.len = if accepted == drafted {
            (self.len * 2).min(DRAFT_MAX)
        } else {
            DRAFT_MIN
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(ids: &[i32]) -> Vec<LlamaToken> {
        ids.iter().copied().map(LlamaToken).collect()
    }

    #[test]
    fn drafts_what_follows_the_last_output_in_the_source() {
        let mut d = Drafter::new(tokens(&[1, 2, 3, 4, 5, 6, 7]));
        assert_eq!(d.draft(&tokens(&[1, 2]), 100), tokens(&[3, 4, 5, 6]));
        assert_eq!(d.draft(&tokens(&[1, 2, 3, 4, 5, 6, 7]), 100), tokens(&[]));
    }

    #[test]
    fn skips_over_text_the_model_removed() {
        // Source "a b um c d": the model wrote "a b c".
        let mut d = Drafter::new(tokens(&[1, 2, 99, 3, 4]));
        d.draft(&tokens(&[1, 2]), 100);
        assert_eq!(d.draft(&tokens(&[1, 2, 3]), 100), tokens(&[4]));
    }

    #[test]
    fn repeated_token_matches_ahead_of_the_cursor() {
        let mut d = Drafter::new(tokens(&[5, 1, 2, 3, 5, 8, 9]));
        d.draft(&tokens(&[1, 2, 3]), 100);
        assert_eq!(d.draft(&tokens(&[7, 5]), 100), tokens(&[8, 9]));
    }

    #[test]
    fn draft_respects_the_token_budget_and_adapts() {
        let source: Vec<i32> = (0..64).collect();
        let mut d = Drafter::new(tokens(&source));
        assert_eq!(d.draft(&tokens(&[0]), 2).len(), 2);
        assert!(d.draft(&tokens(&[0]), 0).is_empty());
        d.record(4, 4);
        assert_eq!(d.draft(&tokens(&[0]), 100).len(), 8);
        for _ in 0..5 {
            d.record(4, 4);
        }
        assert_eq!(d.draft(&tokens(&[0]), 100).len(), DRAFT_MAX);
        d.record(1, 4);
        assert_eq!(d.draft(&tokens(&[0]), 100).len(), DRAFT_MIN);
    }

    #[test]
    fn no_source_means_no_draft() {
        assert!(Drafter::new(Vec::new()).draft(&tokens(&[1]), 10).is_empty());
    }
}
