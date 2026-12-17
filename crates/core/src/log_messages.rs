//! Utilities for splitting and assigning Solana transaction log messages
//! to individual instructions.

use super::instruction::InstructionUpdate;
use crate::Pubkey;

/// Structural shape of a Solana log line. Matching is on the line's structure,
/// not substrings, so a `Program log:` payload containing `invoke [2]` is `Other`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LogLineKind {
    /// `Program <pubkey> invoke [<n>]`
    Invoke,
    /// `Program <pubkey> success` or `Program <pubkey> failed: ...`
    Close,
    /// Anything else.
    Other,
}

/// Classify a Solana log line.
///
/// A line is only an `Invoke` or `Close` if its second whitespace-separated
/// token is a real pubkey-shaped string — i.e. *not* one of the reserved
/// runtime tags `log:`, `data:`, `return:`. This rejects adversarial
/// `Program log: ... invoke [2]` payloads from being misclassified.
pub(crate) fn classify_log_line(line: &str) -> LogLineKind {
    let Some(rest) = line.strip_prefix("Program ") else {
        return LogLineKind::Other;
    };

    // Second token must be a pubkey, not a runtime-reserved tag.
    let Some((second, tail)) = rest.split_once(' ') else {
        return LogLineKind::Other;
    };
    if matches!(second, "log:" | "data:" | "return:") {
        return LogLineKind::Other;
    }

    // Invoke shape: `invoke [<digits>]`.
    if let Some(after_invoke) = tail.strip_prefix("invoke [")
        && let Some(digits) = after_invoke.split(']').next()
        && !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit())
    {
        return LogLineKind::Invoke;
    }

    // Close shape: literal `success` or starts with `failed:`.
    if tail == "success" || tail.starts_with("failed:") {
        return LogLineKind::Close;
    }

    LogLineKind::Other
}

///
/// Walk the transaction log messages and assign each instruction's log slice.
///
/// Solana logs follow a strict nesting structure:
///
/// ```text
/// Program ABC invoke [1]      ← outer instruction 0
///   Program log: hello
///   Program DEF invoke [2]    ← inner instruction 0.0
///     Program log: inner
///   Program DEF success
/// Program ABC success
/// ```
///
/// Each instruction receives all log lines from its `invoke` through its
/// `success`/`failed` (inclusive), including lines from inner instructions.
///
pub(crate) fn assign_log_messages(logs: &[String], outer: &mut [InstructionUpdate]) {
    if logs.is_empty() || outer.is_empty() {
        return;
    }

    let mut cursor = 0;

    for ix in outer.iter_mut() {
        // A precompile writes no invoke line, and a cut log can keep a lone inner one. So an
        // outer instruction only takes the next `invoke [1]` line if that line names its program.
        let Some(pos) = (cursor..logs.len()).find(|&pos| is_outer_invoke(&logs[pos])) else {
            break;
        };

        if invoked_program(&logs[pos]) != Some(ix.program) {
            continue;
        }

        cursor = assign_logs_recursive(logs, pos, ix);
    }
}

/// A real `Program <pubkey> invoke [1]` line, not a `Program log:` payload with that text.
fn is_outer_invoke(line: &str) -> bool {
    classify_log_line(line) == LogLineKind::Invoke && line.contains(" invoke [1]")
}

/// The program that a `Program <pubkey> invoke [<n>]` line names.
fn invoked_program(line: &str) -> Option<Pubkey> {
    line.strip_prefix("Program ")?
        .split_once(' ')?
        .0
        .parse()
        .ok()
}

///
/// The `Program data:` payloads that `program` logs in its own frames. `program` is the base58
/// text that the `Pubkey` `Display` impl writes; debug builds panic on other text. A payload from
/// another program that it calls is skipped, and `Program log:` text never opens or closes a
/// frame.
/// The scan stops at a `Log truncated` line: Agave writes it where the log limit first drops
/// a line, and invoke or close lines after it can be missing. For the same reason, `logs` must
/// not start after such a line. [`InstructionUpdate::event_log_messages`] is empty for an
/// instruction that does. Agave joins the base64 parts of one payload with a space
/// ([`stable_log.rs`](https://github.com/anza-xyz/agave/blob/a203300045b405f86c9c84308b2eae76af69ac3b/program-runtime/src/stable_log.rs#L20-L61)).
///
/// Example output:
///
/// ```rust, ignore
/// // Program PROG invoke [1]
/// // Program data: AQID
/// // Program OTHER invoke [2]
/// // Program data: BAUG
/// // Program OTHER success
/// // Log truncated
/// // Program data: BwgJ
/// assert_eq!(program_data(&logs, "PROG"), ["AQID"]);
/// ```
///
#[must_use]
pub fn program_data<'a>(logs: &'a [String], program: &str) -> Vec<&'a str> {
    debug_assert!(
        bs58::decode(program)
            .into_vec()
            .is_ok_and(|key| key.len() == 32),
        "program must be the base58 text of a 32-byte key",
    );

    // One entry per open frame: true when `program` owns it.
    let mut frames = Vec::new();
    let mut payloads = Vec::new();

    for line in logs {
        if line == "Log truncated" {
            break;
        }

        match classify_log_line(line) {
            // Agave prints the id from a Pubkey, so a text match is a key match. Any other id
            // still opens a frame for its close line to pop.
            LogLineKind::Invoke => frames.push(line.split(' ').nth(1) == Some(program)),
            LogLineKind::Close => {
                frames.pop();
            },
            LogLineKind::Other => {
                if let Some(payload) = line.strip_prefix("Program data: ")
                    && frames.last().copied() == Some(true)
                {
                    payloads.push(payload);
                }
            },
        }
    }

    payloads
}

/// Recursively assign log lines to an instruction and its inner instructions.
///
/// `invoke_pos` must be the index of the invoke line of `ix`. Returns the new cursor position
/// (index of the first unconsumed log line).
fn assign_logs_recursive(logs: &[String], invoke_pos: usize, ix: &mut InstructionUpdate) -> usize {
    // Walk forward from the invoke line, tracking depth to find the matching
    // success/failed line that closes this instruction.
    let mut depth: u32 = 1;
    let mut pos = invoke_pos + 1;
    let mut inner_idx = 0;

    while pos < logs.len() && depth > 0 {
        match classify_log_line(&logs[pos]) {
            LogLineKind::Invoke => {
                // Entering a nested instruction — assign logs to the
                // corresponding inner instruction if one exists.
                if inner_idx < ix.inner.len() {
                    pos = assign_logs_recursive(logs, pos, &mut ix.inner[inner_idx]);
                    inner_idx += 1;
                    continue;
                }
                depth += 1;
            },
            LogLineKind::Close => {
                depth -= 1;
                if depth == 0 {
                    ix.log_range = invoke_pos..(pos + 1);
                    return pos + 1;
                }
            },
            LogLineKind::Other => {},
        }

        pos += 1;
    }

    // Fallback: if we never found a matching close, take everything from invoke to end.
    ix.log_range = invoke_pos..pos;

    pos
}

///
/// Split transaction logs by outer instruction index.
///
/// Returns one entry per `Program ... invoke [1]` line, from that line through
/// its `Program ... success`/`failed`. A precompile writes no lines, so entry `i`
/// is not always outer instruction `i`. Use `InstructionUpdate::log_messages()` for the
/// logs of one instruction.
///
#[must_use]
pub fn split_logs_by_outer_ix(logs: &[String]) -> Vec<Vec<String>> {
    let mut result: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut depth: u32 = 0;

    for line in logs {
        if depth == 0 && is_outer_invoke(line) {
            if !current.is_empty() {
                result.push(std::mem::take(&mut current));
            }

            depth = 1;

            current.push(line.clone());
        } else if depth > 0 {
            match classify_log_line(line) {
                LogLineKind::Invoke => depth += 1,
                LogLineKind::Close => depth -= 1,
                LogLineKind::Other => {},
            }

            current.push(line.clone());
        }
    }

    if !current.is_empty() {
        result.push(current);
    }

    result
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        instruction::{InstructionShared, Path},
        KeyBytes,
    };

    /// Test logs name the outer programs `P1` and `P2`; the rule needs their real base58 keys.
    fn log_lines(lines: &[&str]) -> Vec<String> {
        let p1 = KeyBytes::<32>::new([1; 32]).to_string();
        let p2 = KeyBytes::<32>::new([2; 32]).to_string();

        lines
            .iter()
            .map(|line| line.replace("P1", &p1).replace("P2", &p2))
            .collect()
    }

    #[test]
    fn test_assign_log_messages() {
        let logs = log_lines(&[
            "Program P1 invoke [1]",
            "Program log: outer hello",
            "Program DEF invoke [2]",
            "Program log: inner hello",
            "Program DEF success",
            "Program P1 consumed 5000 units",
            "Program P1 success",
        ]);

        let shared = Arc::new(InstructionShared {
            log_messages: logs.clone(),
            ..InstructionShared::default()
        });

        // Build a simple instruction tree: outer ix with one inner ix
        let mut outer = vec![InstructionUpdate {
            program: KeyBytes::new([1; 32]),
            accounts: vec![],
            data: vec![],
            shared: Arc::clone(&shared),
            inner: vec![InstructionUpdate {
                program: KeyBytes::new([2; 32]),
                accounts: vec![],
                data: vec![],
                shared: Arc::clone(&shared),
                inner: vec![],
                path: Path::from(vec![0, 0]),
                log_range: 0..0,
            }],
            path: Path::new_single(0),
            log_range: 0..0,
        }];

        assign_log_messages(&shared.log_messages, &mut outer);

        // Outer instruction gets all logs (invoke through success, inclusive)
        assert_eq!(outer[0].log_messages().len(), 7);
        assert_eq!(outer[0].log_messages()[0], logs[0]);
        assert_eq!(outer[0].log_messages()[6], logs[6]);

        // Inner instruction gets its own slice
        assert_eq!(outer[0].inner[0].log_messages().len(), 3);
        assert_eq!(
            outer[0].inner[0].log_messages()[0],
            "Program DEF invoke [2]"
        );
        assert_eq!(outer[0].inner[0].log_messages()[2], "Program DEF success");
    }

    #[test]
    fn test_assign_log_messages_multiple_outer() {
        let logs = log_lines(&[
            "Program P1 invoke [1]",
            "Program log: first",
            "Program P1 success",
            "Program P2 invoke [1]",
            "Program log: second",
            "Program P2 success",
        ]);

        let shared = Arc::new(InstructionShared {
            log_messages: logs.clone(),
            ..InstructionShared::default()
        });

        let mut outer = vec![
            InstructionUpdate {
                program: KeyBytes::new([1; 32]),
                accounts: vec![],
                data: vec![],
                shared: Arc::clone(&shared),
                inner: vec![],
                path: Path::new_single(0),
                log_range: 0..0,
            },
            InstructionUpdate {
                program: KeyBytes::new([2; 32]),
                accounts: vec![],
                data: vec![],
                shared: Arc::clone(&shared),
                inner: vec![],
                path: Path::new_single(1),
                log_range: 0..0,
            },
        ];

        assign_log_messages(&shared.log_messages, &mut outer);

        assert_eq!(outer[0].log_messages().len(), 3);
        assert_eq!(outer[0].log_messages()[1], "Program log: first");

        assert_eq!(outer[1].log_messages().len(), 3);
        assert_eq!(outer[1].log_messages()[1], "Program log: second");
    }

    /// Regression for #186: a handler asking for its own program's logs must not
    /// see lines from inner CPIs.
    #[test]
    fn direct_log_messages_excludes_inner_cpi_lines() {
        let logs = log_lines(&[
            "Program P1 invoke [1]",
            "Program log: ray_log: swap-base-in",
            "Program TOKEN invoke [2]",
            "Program log: Instruction: Transfer",
            "Program TOKEN success",
            "Program log: ray_log: swap done",
            "Program P1 success",
        ]);

        let shared = Arc::new(InstructionShared {
            log_messages: logs.clone(),
            ..InstructionShared::default()
        });

        let mut outer = vec![InstructionUpdate {
            program: KeyBytes::new([1; 32]),
            accounts: vec![],
            data: vec![],
            shared: Arc::clone(&shared),
            inner: vec![InstructionUpdate {
                program: KeyBytes::new([2; 32]),
                accounts: vec![],
                data: vec![],
                shared: Arc::clone(&shared),
                inner: vec![],
                path: Path::from(vec![0, 0]),
                log_range: 0..0,
            }],
            path: Path::new_single(0),
            log_range: 0..0,
        }];

        assign_log_messages(&shared.log_messages, &mut outer);

        let direct: Vec<&str> = outer[0].direct_log_messages().collect();

        assert_eq!(
            direct,
            log_lines(&[
                "Program P1 invoke [1]",
                "Program log: ray_log: swap-base-in",
                "Program log: ray_log: swap done",
                "Program P1 success",
            ]),
            "direct_log_messages must skip inner CPI lines"
        );

        let inner_direct: Vec<&str> = outer[0].inner[0].direct_log_messages().collect();
        assert_eq!(
            inner_direct,
            vec![
                "Program TOKEN invoke [2]",
                "Program log: Instruction: Transfer",
                "Program TOKEN success",
            ],
            "inner ix direct_log_messages contains only its own lines"
        );
    }

    /// Edge case: inner CPI ends with `failed:` rather than `success`. The
    /// closing line still pops depth, so the outer program's trailing line
    /// must be visible.
    #[test]
    fn direct_log_messages_handles_failed_inner_cpi() {
        let logs = log_lines(&[
            "Program P1 invoke [1]",
            "Program TOKEN invoke [2]",
            "Program TOKEN failed: custom error",
            "Program log: ray_log: recovering",
            "Program P1 success",
        ]);

        let shared = Arc::new(InstructionShared {
            log_messages: logs.clone(),
            ..InstructionShared::default()
        });

        let mut outer = vec![InstructionUpdate {
            program: KeyBytes::new([1; 32]),
            accounts: vec![],
            data: vec![],
            shared: Arc::clone(&shared),
            inner: vec![InstructionUpdate {
                program: KeyBytes::new([2; 32]),
                accounts: vec![],
                data: vec![],
                shared: Arc::clone(&shared),
                inner: vec![],
                path: Path::from(vec![0, 0]),
                log_range: 0..0,
            }],
            path: Path::new_single(0),
            log_range: 0..0,
        }];

        assign_log_messages(&shared.log_messages, &mut outer);

        let direct: Vec<&str> = outer[0].direct_log_messages().collect();
        assert_eq!(
            direct,
            log_lines(&[
                "Program P1 invoke [1]",
                "Program log: ray_log: recovering",
                "Program P1 success",
            ])
        );
    }

    /// With no inner CPIs, `direct_log_messages()` equals `log_messages()`.
    #[test]
    fn direct_log_messages_flat_ix_equals_log_messages() {
        let logs = log_lines(&[
            "Program P1 invoke [1]",
            "Program log: nothing nested here",
            "Program log: another line",
            "Program P1 success",
        ]);

        let shared = Arc::new(InstructionShared {
            log_messages: logs.clone(),
            ..InstructionShared::default()
        });

        let mut outer = vec![InstructionUpdate {
            program: KeyBytes::new([1; 32]),
            accounts: vec![],
            data: vec![],
            shared: Arc::clone(&shared),
            inner: vec![],
            path: Path::new_single(0),
            log_range: 0..0,
        }];

        assign_log_messages(&shared.log_messages, &mut outer);

        let full: Vec<&str> = outer[0].log_messages().iter().map(String::as_str).collect();
        let direct: Vec<&str> = outer[0].direct_log_messages().collect();
        assert_eq!(direct, full, "flat ix: direct must equal full");
    }

    /// A -> B -> C: A's direct view skips every line while B or C is on the stack.
    #[test]
    fn direct_log_messages_filters_three_deep_cpi() {
        let logs = log_lines(&[
            "Program P1 invoke [1]",
            "Program log: A start",
            "Program B invoke [2]",
            "Program log: B start",
            "Program C invoke [3]",
            "Program log: C only",
            "Program C success",
            "Program log: B middle",
            "Program B success",
            "Program log: A end",
            "Program P1 success",
        ]);

        let shared = Arc::new(InstructionShared {
            log_messages: logs.clone(),
            ..InstructionShared::default()
        });

        let mut outer = vec![InstructionUpdate {
            program: KeyBytes::new([1; 32]),
            accounts: vec![],
            data: vec![],
            shared: Arc::clone(&shared),
            inner: vec![InstructionUpdate {
                program: KeyBytes::new([2; 32]),
                accounts: vec![],
                data: vec![],
                shared: Arc::clone(&shared),
                inner: vec![InstructionUpdate {
                    program: KeyBytes::new([3; 32]),
                    accounts: vec![],
                    data: vec![],
                    shared: Arc::clone(&shared),
                    inner: vec![],
                    path: Path::from(vec![0, 0, 0]),
                    log_range: 0..0,
                }],
                path: Path::from(vec![0, 0]),
                log_range: 0..0,
            }],
            path: Path::new_single(0),
            log_range: 0..0,
        }];

        assign_log_messages(&shared.log_messages, &mut outer);

        let direct: Vec<&str> = outer[0].direct_log_messages().collect();
        assert_eq!(
            direct,
            log_lines(&[
                "Program P1 invoke [1]",
                "Program log: A start",
                "Program log: A end",
                "Program P1 success",
            ])
        );
    }

    /// An outer ix keeps its own `Program data:` and drops an inner CPI's, which
    /// Anchor-event handlers rely on.
    #[test]
    fn direct_log_messages_keeps_own_program_data_drops_inner() {
        let logs = log_lines(&[
            "Program P1 invoke [1]",
            "Program data: OUTER_PAYLOAD_BASE64==",
            "Program INNER invoke [2]",
            "Program data: INNER_PAYLOAD_BASE64==",
            "Program INNER success",
            "Program P1 success",
        ]);

        let shared = Arc::new(InstructionShared {
            log_messages: logs.clone(),
            ..InstructionShared::default()
        });

        let mut outer = vec![InstructionUpdate {
            program: KeyBytes::new([1; 32]),
            accounts: vec![],
            data: vec![],
            shared: Arc::clone(&shared),
            inner: vec![InstructionUpdate {
                program: KeyBytes::new([2; 32]),
                accounts: vec![],
                data: vec![],
                shared: Arc::clone(&shared),
                inner: vec![],
                path: Path::from(vec![0, 0]),
                log_range: 0..0,
            }],
            path: Path::new_single(0),
            log_range: 0..0,
        }];

        assign_log_messages(&shared.log_messages, &mut outer);

        let direct: Vec<&str> = outer[0].direct_log_messages().collect();
        assert!(
            direct.contains(&"Program data: OUTER_PAYLOAD_BASE64=="),
            "outer Program data: must be preserved"
        );
        assert!(
            !direct.contains(&"Program data: INNER_PAYLOAD_BASE64=="),
            "inner Program data: must be filtered out"
        );
    }

    /// `Program return:` lines sit just before `success` at depth 1 and are kept.
    #[test]
    fn direct_log_messages_keeps_program_return() {
        let logs = log_lines(&[
            "Program P1 invoke [1]",
            "Program return: P1 8fo2SxUAAAA=",
            "Program P1 success",
        ]);

        let shared = Arc::new(InstructionShared {
            log_messages: logs.clone(),
            ..InstructionShared::default()
        });

        let mut outer = vec![InstructionUpdate {
            program: KeyBytes::new([1; 32]),
            accounts: vec![],
            data: vec![],
            shared: Arc::clone(&shared),
            inner: vec![],
            path: Path::new_single(0),
            log_range: 0..0,
        }];

        assign_log_messages(&shared.log_messages, &mut outer);

        let direct: Vec<&str> = outer[0].direct_log_messages().collect();
        assert_eq!(
            direct,
            log_lines(&[
                "Program P1 invoke [1]",
                "Program return: P1 8fo2SxUAAAA=",
                "Program P1 success",
            ])
        );
    }

    /// Regression for tx
    /// `bLyrwGENd4hog5k5aVbtxz5jrpDmUEQR62GyWzbJHdjwdgPTz8LhY5WV9dUjX6zsHycUaigFLxaj4LYZ6QBQQz9`:
    /// `Program log: Order failed: ...` must not close the frame and drop the
    /// trailing `Program data:` payload.
    #[test]
    fn direct_log_messages_ignores_failed_in_program_log_payload() {
        let logs: Vec<String> = vec![
            "Program ComputeBudget111111111111111111111111111111 invoke [1]",
            "Program ComputeBudget111111111111111111111111111111 success",
            "Program ComputeBudget111111111111111111111111111111 invoke [1]",
            "Program ComputeBudget111111111111111111111111111111 success",
            "Program 3ZZuTbwC6aJbvteyVxXUS7gtFYdf7AuXeitx6VyvjvUp invoke [1]",
            "Program log: Instruction: FillBuyOrder",
            "Program log: Order failed: 4eef0e8bd59547c7a78c42466a6f99de - 8 contracts",
            "Program data: PLOdAKSDJuxLZszcvjrux1i3dIf1tgBQ0nQMjTMRL5pL1u21Iyqb6SA",
            "Program 3ZZuTbwC6aJbvteyVxXUS7gtFYdf7AuXeitx6VyvjvUp consumed 25636 of 31932 compute \
             units",
            "Program 3ZZuTbwC6aJbvteyVxXUS7gtFYdf7AuXeitx6VyvjvUp success",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        // Classifier-level guarantee.
        assert_eq!(
            classify_log_line(
                "Program log: Order failed: 4eef0e8bd59547c7a78c42466a6f99de - 8 contracts",
            ),
            LogLineKind::Other,
            "`Program log:` payload starting with `failed:` must not be a Close",
        );

        // split_logs_by_outer_ix groups all 10 lines into 3 outer ixs (2 + 2 + 6).
        let groups = split_logs_by_outer_ix(&logs);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[2].len(), 6);
        assert_eq!(
            groups[2][2],
            "Program log: Order failed: 4eef0e8bd59547c7a78c42466a6f99de - 8 contracts",
        );
        assert_eq!(
            groups[2][5],
            "Program 3ZZuTbwC6aJbvteyVxXUS7gtFYdf7AuXeitx6VyvjvUp success",
        );

        // assign_log_messages + direct_log_messages: the depth-1 `failed:`
        // payload, the trailing `Program data:`, and the consumed-units line
        // must all survive on the FillBuyOrder ix.
        let shared = Arc::new(InstructionShared {
            log_messages: logs.clone(),
            ..InstructionShared::default()
        });

        let programs = [
            "ComputeBudget111111111111111111111111111111",
            "ComputeBudget111111111111111111111111111111",
            "3ZZuTbwC6aJbvteyVxXUS7gtFYdf7AuXeitx6VyvjvUp",
        ];
        let mut outer = programs
            .iter()
            .zip(0u32..)
            .map(|(program, i)| InstructionUpdate {
                program: program.parse().unwrap(),
                accounts: vec![],
                data: vec![],
                shared: Arc::clone(&shared),
                inner: vec![],
                path: Path::new_single(i),
                log_range: 0..0,
            })
            .collect::<Vec<_>>();

        assign_log_messages(&shared.log_messages, &mut outer);

        let direct: Vec<&str> = outer[2].direct_log_messages().collect();
        assert_eq!(direct, vec![
            "Program 3ZZuTbwC6aJbvteyVxXUS7gtFYdf7AuXeitx6VyvjvUp invoke [1]",
            "Program log: Instruction: FillBuyOrder",
            "Program log: Order failed: 4eef0e8bd59547c7a78c42466a6f99de - 8 contracts",
            "Program data: PLOdAKSDJuxLZszcvjrux1i3dIf1tgBQ0nQMjTMRL5pL1u21Iyqb6SA",
            "Program 3ZZuTbwC6aJbvteyVxXUS7gtFYdf7AuXeitx6VyvjvUp consumed 25636 of 31932 compute \
             units",
            "Program 3ZZuTbwC6aJbvteyVxXUS7gtFYdf7AuXeitx6VyvjvUp success",
        ]);
    }

    /// Mainnet tx
    /// `2ncVUzCoYtDGmn2zWkBJ9n2x2vrPh3Wo3QtwyJV1bjPUBKF1DsZ3cPbXsyE9HbPNeaavmqz1gVhhXE9NB24Ey3mY`:
    /// the Ed25519 precompile at index 2 writes no lines, so index 3 keeps its own.
    #[test]
    fn precompile_does_not_take_the_next_instruction_logs() {
        let logs: Vec<String> = vec![
            "Program ComputeBudget111111111111111111111111111111 invoke [1]",
            "Program ComputeBudget111111111111111111111111111111 success",
            "Program ComputeBudget111111111111111111111111111111 invoke [1]",
            "Program ComputeBudget111111111111111111111111111111 success",
            "Program FRMiX94PWHbndvySq8xyRx185GvPeggUeKaLmZgVdd4 invoke [1]",
            "Program log: Instruction: ExecutionQueueV5CommitMarket",
            "Program data: aFjH8A2ZyP0aL9ziadZV",
            "Program FRMiX94PWHbndvySq8xyRx185GvPeggUeKaLmZgVdd4 consumed 11861 of 31700 compute \
             units",
            "Program FRMiX94PWHbndvySq8xyRx185GvPeggUeKaLmZgVdd4 success",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let shared = Arc::new(InstructionShared {
            log_messages: logs.clone(),
            ..InstructionShared::default()
        });

        let programs = [
            "ComputeBudget111111111111111111111111111111",
            "ComputeBudget111111111111111111111111111111",
            "Ed25519SigVerify111111111111111111111111111",
            "FRMiX94PWHbndvySq8xyRx185GvPeggUeKaLmZgVdd4",
        ];
        let mut outer = programs
            .iter()
            .zip(0u32..)
            .map(|(program, i)| InstructionUpdate {
                program: program.parse().unwrap(),
                accounts: vec![],
                data: vec![],
                shared: Arc::clone(&shared),
                inner: vec![],
                path: Path::new_single(i),
                log_range: 0..0,
            })
            .collect::<Vec<_>>();

        assign_log_messages(&shared.log_messages, &mut outer);

        assert!(outer[2].log_messages().is_empty());
        assert_eq!(outer[3].log_range, 4..9);
    }

    /// The log limit can drop an outer `invoke [1]` line but keep a shorter `invoke [2]` line
    /// after it.
    #[test]
    fn truncated_logs_do_not_give_an_inner_line_to_an_outer_instruction() {
        let logs = log_lines(&[
            "Program P1 invoke [1]",
            "Program P1 success",
            "Log truncated",
            "Program 11111111111111111111111111111111 invoke [2]",
        ]);

        let shared = Arc::new(InstructionShared {
            log_messages: logs,
            ..InstructionShared::default()
        });

        let system: Pubkey = "11111111111111111111111111111111".parse().unwrap();
        let mut outer = [KeyBytes::new([1; 32]), KeyBytes::new([2; 32]), system]
            .into_iter()
            .zip(0u32..)
            .map(|(program, i)| InstructionUpdate {
                program,
                accounts: vec![],
                data: vec![],
                shared: Arc::clone(&shared),
                inner: vec![],
                path: Path::new_single(i),
                log_range: 0..0,
            })
            .collect::<Vec<_>>();

        assign_log_messages(&shared.log_messages, &mut outer);

        assert_eq!(outer[0].log_range, 0..2);
        assert!(outer[1].log_messages().is_empty());
        assert!(outer[2].log_messages().is_empty());
    }

    /// The log limit dropped a called program's `invoke [2]` line but kept its shorter data
    /// line, so the payload sits in the caller's frame.
    #[test]
    fn program_data_stops_at_log_truncated() {
        let logs = log_lines(&[
            "Program P1 invoke [1]",
            "Log truncated",
            "Program data: AQIDBAUGBwgJCgsM",
        ]);

        assert!(program_data(&logs, &KeyBytes::<32>::new([1; 32]).to_string()).is_empty());
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "base58 text of a 32-byte key")]
    fn program_data_rejects_text_that_is_not_a_key() { let _ = program_data(&[], "not a key"); }

    /// Every balanced log of up to 6 lines whose frames belong to the target or to an id one
    /// char off, with data or `Program log:` spoof lines, and a `Log truncated` at each cut.
    #[test]
    fn program_data_returns_the_target_frame_payloads_on_every_small_log() {
        const MAX_LINES: usize = 6;

        #[derive(Default)]
        struct Logs {
            /// The target first, then two ids one char off.
            ids: [String; 3],
            lines: Vec<String>,
            /// The payload of a data line that a target frame wrote.
            want: Vec<Option<String>>,
            frames: Vec<usize>,
            runs: usize,
            non_empty: usize,
        }

        impl Logs {
            fn push(&mut self, line: String, want: Option<String>) {
                self.lines.push(line);
                self.want.push(want);
            }

            fn pop(&mut self) {
                self.lines.pop();
                self.want.pop();
            }

            fn walk(&mut self) {
                let (used, open) = (self.lines.len(), self.frames.len());

                if open == 0 && used > 0 {
                    self.check();
                }

                // Leave room for the close line of every open frame.
                if used + open + 2 <= MAX_LINES {
                    for id in 0..self.ids.len() {
                        self.push(
                            format!("Program {} invoke [{}]", self.ids[id], open + 1),
                            None,
                        );
                        self.frames.push(id);
                        self.walk();
                        self.frames.pop();
                        self.pop();
                    }
                }

                let Some(&top) = self.frames.last() else {
                    return;
                };

                if used + open < MAX_LINES {
                    for payload in [format!("p{used}"), format!("p{used} AQ==")] {
                        let want = (top == 0).then(|| payload.clone());

                        self.push(format!("Program data: {payload}"), want);
                        self.walk();
                        self.pop();
                    }

                    for spoof in ["Program log: invoke [2]", "Program log: success"] {
                        self.push(spoof.to_owned(), None);
                        self.walk();
                        self.pop();
                    }
                }

                self.frames.pop();

                for close in ["success", "failed: custom program error: 0x1"] {
                    self.push(format!("Program {} {close}", self.ids[top]), None);
                    self.walk();
                    self.pop();
                }

                self.frames.push(top);
            }

            /// No marker, then a marker at each cut followed by nothing, the rest, or one later
            /// line: Agave keeps a later line that still fits.
            fn check(&mut self) {
                let (n, all) = (self.lines.len(), self.lines.clone());

                self.run(&all, n);

                for cut in 0..=n {
                    let mut tails = vec![vec![], (cut..n).collect::<Vec<_>>()];
                    tails.extend((cut..n).map(|later| vec![later]));

                    for tail in tails {
                        let mut logs = self.lines[..cut].to_vec();

                        logs.push("Log truncated".to_owned());
                        logs.extend(tail.iter().map(|&at| self.lines[at].clone()));
                        self.run(&logs, cut);
                    }
                }
            }

            fn run(&mut self, logs: &[String], cut: usize) {
                let want: Vec<&str> = self.want[..cut]
                    .iter()
                    .flatten()
                    .map(String::as_str)
                    .collect();

                self.runs += 1;
                self.non_empty += usize::from(!want.is_empty());

                assert_eq!(program_data(logs, &self.ids[0]), want, "{logs:#?}");
            }
        }

        let target = KeyBytes::<32>::new([1; 32]).to_string();
        let ids = [
            target.clone(),
            target[..target.len() - 1].to_owned(),
            format!("{target}1"),
        ];

        let mut logs = Logs {
            ids,
            ..Logs::default()
        };
        logs.walk();

        // A generator change that drops shapes fails here.
        assert_eq!(logs.runs, 315_660);
        assert!(logs.non_empty > 0);
    }

    /// Agave writes `Log truncated` once per transaction. Here an earlier instruction holds it,
    /// so the logs of the target have no marker.
    #[test]
    fn event_log_messages_are_empty_after_an_earlier_log_truncated() {
        let logs = log_lines(&[
            "Program P1 invoke [1]",
            "Log truncated",
            "Program P1 success",
            "Program P2 invoke [1]",
            "Program data: AQIDBAUGBwgJCgsM",
        ]);

        let shared = Arc::new(InstructionShared {
            log_messages: logs,
            ..InstructionShared::default()
        });

        let mut outer = [KeyBytes::new([1; 32]), KeyBytes::new([2; 32])]
            .into_iter()
            .zip(0u32..)
            .map(|(program, i)| InstructionUpdate {
                program,
                accounts: vec![],
                data: vec![],
                shared: Arc::clone(&shared),
                inner: vec![],
                path: Path::new_single(i),
                log_range: 0..0,
            })
            .collect::<Vec<_>>();

        assign_log_messages(&shared.log_messages, &mut outer);

        assert_eq!(outer[1].log_range, 3..5);
        let p2 = KeyBytes::<32>::new([2; 32]).to_string();
        assert!(program_data(outer[1].event_log_messages(), &p2).is_empty());
    }

    /// Covers payloads that mimic invoke/close lines for every caller of the
    /// classifier.
    #[test]
    fn classify_log_line_covers_all_shapes() {
        // Real invokes
        assert_eq!(
            classify_log_line("Program ABC invoke [1]"),
            LogLineKind::Invoke
        );
        assert_eq!(
            classify_log_line("Program ABC invoke [2]"),
            LogLineKind::Invoke
        );
        assert_eq!(
            classify_log_line("Program ABC invoke [99]"),
            LogLineKind::Invoke
        );

        // Real closes
        assert_eq!(classify_log_line("Program ABC success"), LogLineKind::Close);
        assert_eq!(
            classify_log_line("Program ABC failed: custom error: 0x1"),
            LogLineKind::Close
        );

        // Runtime-tagged lines are Other regardless of payload
        assert_eq!(classify_log_line("Program log: hello"), LogLineKind::Other);
        assert_eq!(
            classify_log_line("Program log: invoke [2]"),
            LogLineKind::Other
        );
        assert_eq!(
            classify_log_line("Program log: success"),
            LogLineKind::Other
        );
        assert_eq!(
            classify_log_line("Program log: failed: nope"),
            LogLineKind::Other
        );
        assert_eq!(
            classify_log_line("Program data: BASE64=="),
            LogLineKind::Other
        );
        assert_eq!(
            classify_log_line("Program return: ABC abc="),
            LogLineKind::Other
        );

        // Compute-units consumption line is Other (not a close)
        assert_eq!(
            classify_log_line("Program ABC consumed 1234 of 200000 compute units"),
            LogLineKind::Other,
        );

        // Non-Program lines are Other
        assert_eq!(classify_log_line("just a random log"), LogLineKind::Other);
        assert_eq!(classify_log_line(""), LogLineKind::Other);
        assert_eq!(classify_log_line("Program "), LogLineKind::Other);

        // Malformed invoke variants are Other
        assert_eq!(
            classify_log_line("Program ABC invoke []"),
            LogLineKind::Other
        );
        assert_eq!(
            classify_log_line("Program ABC invoke [abc]"),
            LogLineKind::Other
        );
        assert_eq!(
            classify_log_line("Program ABC invoke 1"),
            LogLineKind::Other
        );
    }
}
