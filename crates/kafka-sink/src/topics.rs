use std::time::{Duration, Instant};

use rdkafka::{
    consumer::{BaseConsumer, Consumer},
    error::KafkaError,
    ClientConfig, Message, TopicPartitionList,
};

use crate::{config::KafkaSinkConfig, events::TransactionSlotCommitEvent};

const MAX_STARTUP_CHECKPOINT_SCAN_OFFSETS: i64 = 256;
const STARTUP_CHECKPOINT_SCAN_DEADLINE: Duration = Duration::from_secs(5);

/// Last committed block info from a slots topic.
#[derive(Debug, Clone, Copy)]
pub struct LastCommitted {
    pub slot: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LastCommittedCandidate {
    slot: u64,
    offset: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TailScanResult {
    candidate: Option<LastCommittedCandidate>,
    visible_messages: usize,
}

/// Read the latest committed transaction slot from a topic for resumption.
/// Returns None if the topic is empty or doesn't exist.
pub fn read_last_committed_transaction_block(
    config: &KafkaSinkConfig,
) -> Result<Option<LastCommitted>, String> {
    read_last_slot_from_topic(config, &config.transaction_slots_topic)
}

/// Read the latest committed account slot for resumption.
/// Returns None if the topic is empty or doesn't exist.
pub fn read_last_committed_account_block(
    config: &KafkaSinkConfig,
) -> Result<Option<LastCommitted>, String> {
    read_last_slot_from_topic(config, &config.account_slots_topic)
}

/// Read the last committed slot from a Kafka topic by scanning backward from the tail.
/// Tries to parse as a slot commit event, falls back to any JSON with a "slot" field.
fn read_last_slot_from_topic(
    config: &KafkaSinkConfig,
    topic: &str,
) -> Result<Option<LastCommitted>, String> {
    config.validate_credentials().map_err(|e| e.to_string())?;

    let mut client_config = ClientConfig::new();

    client_config
        .set("bootstrap.servers", &config.brokers)
        .set("group.id", "shipstern-startup-reader")
        .set("enable.auto.commit", "false")
        .set("enable.partition.eof", "true")
        .set("isolation.level", "read_committed"); // read only committed kafka transactions

    config.apply_sasl_if_configured(&mut client_config);

    let consumer: BaseConsumer = match client_config.create() {
        Ok(consumer) => consumer,
        Err(e) => {
            return Err(format!(
                "Failed to create startup Kafka consumer for topic {topic}: {e}"
            ));
        },
    };

    let metadata = match consumer.fetch_metadata(Some(topic), Duration::from_secs(5)) {
        Ok(m) => m,
        Err(e) => return Err(format!("Failed to fetch metadata for topic {topic}: {e}")),
    };

    let Some(topic_metadata) = metadata.topics().iter().find(|t| t.name() == topic) else {
        return Ok(None);
    };

    if topic_metadata.partitions().is_empty() {
        tracing::info!(topic, "Topic has no partitions — starting fresh");

        return Ok(None);
    }

    let mut latest: Option<LastCommitted> = None;

    for partition in topic_metadata.partitions() {
        let partition_id = partition.id();

        let (low, high) = consumer
            .fetch_watermarks(topic, partition_id, Duration::from_secs(5))
            .map_err(|e| {
                format!(
                    "Failed to fetch watermarks for topic {topic} partition {partition_id}: {e}"
                )
            })?;

        if high <= low {
            continue;
        }

        let scan_low = startup_scan_low_offset(low, high);

        let scan = read_tail_candidate_in_range(&consumer, topic, partition_id, scan_low, high)?;

        if let Some(candidate) =
            resolve_partition_scan(topic, partition_id, low, high, scan_low, scan)?
        {
            tracing::debug!(
                topic,
                partition = partition_id,
                kafka_offset = candidate.offset,
                slot = candidate.slot,
                "Selected startup checkpoint candidate"
            );

            if latest.is_none_or(|current| candidate.slot > current.slot) {
                latest = Some(LastCommitted {
                    slot: candidate.slot,
                });
            }
        }
    }

    Ok(latest)
}

fn resolve_partition_scan(
    topic: &str,
    partition_id: i32,
    low: i64,
    high: i64,
    scan_low: i64,
    scan: TailScanResult,
) -> Result<Option<LastCommittedCandidate>, String> {
    if let Some(candidate) = scan.candidate {
        return Ok(Some(candidate));
    }

    if scan_low == low && scan.visible_messages == 0 {
        tracing::debug!(
            topic,
            partition = partition_id,
            low,
            high,
            "Partition reached EOF with no visible committed records"
        );
        return Ok(None);
    }

    let scanned_offsets = high - scan_low;

    let reason = if scan_low > low {
        "scan limit reached before finding a checkpoint"
    } else {
        "no parseable checkpoint record found"
    };

    Err(format!(
        "Failed to find committed checkpoint in topic {topic} partition {partition_id} after \
         scanning {scanned_offsets} tail offsets (low={low}, high={high}); {reason}"
    ))
}

fn startup_scan_low_offset(low: i64, high: i64) -> i64 {
    (high - MAX_STARTUP_CHECKPOINT_SCAN_OFFSETS).max(low)
}

fn read_tail_candidate_in_range(
    consumer: &BaseConsumer,
    topic: &str,
    partition_id: i32,
    scan_low: i64,
    scan_high: i64,
) -> Result<TailScanResult, String> {
    let mut tpl = TopicPartitionList::new();

    tpl.add_partition_offset(topic, partition_id, rdkafka::Offset::Offset(scan_low))
        .map_err(|e| {
            format!(
                "Failed to prepare startup checkpoint assignment for topic {topic} partition \
                 {partition_id} offset {scan_low}: {e}"
            )
        })?;

    consumer.assign(&tpl).map_err(|e| {
        format!(
            "Failed to assign startup checkpoint consumer for topic {topic} partition \
             {partition_id} offset {scan_low}: {e}"
        )
    })?;

    consumer
        .seek(
            topic,
            partition_id,
            rdkafka::Offset::Offset(scan_low),
            Duration::from_secs(5),
        )
        .map_err(|e| {
            format!(
                "Failed to seek startup checkpoint consumer for topic {topic} partition \
                 {partition_id} offset {scan_low}: {e}"
            )
        })?;

    scan_partition_messages(
        topic,
        partition_id,
        scan_low,
        scan_high,
        STARTUP_CHECKPOINT_SCAN_DEADLINE,
        |timeout| {
            consumer.poll(timeout).map(|result| {
                result.map(|message| {
                    let partition = message.partition();
                    let offset = message.offset();
                    let candidate =
                        if partition == partition_id && offset >= scan_low && offset < scan_high {
                            message
                                .payload()
                                .and_then(|payload| parse_last_committed_candidate(offset, payload))
                        } else {
                            None
                        };

                    (partition, offset, candidate)
                })
            })
        },
    )
}

fn scan_partition_messages<F>(
    topic: &str,
    partition_id: i32,
    scan_low: i64,
    scan_high: i64,
    timeout: Duration,
    mut poll_next: F,
) -> Result<TailScanResult, String>
where
    F: FnMut(Duration) -> Option<Result<(i32, i64, Option<LastCommittedCandidate>), KafkaError>>,
{
    let deadline = Instant::now() + timeout;
    let mut latest: Option<LastCommittedCandidate> = None;
    let mut visible_messages: usize = 0;

    loop {
        let remaining = match deadline.checked_duration_since(Instant::now()) {
            Some(remaining) if !remaining.is_zero() => remaining,
            _ => {
                return Err(format!(
                    "Timed out waiting for EOF while scanning startup checkpoint for topic \
                     {topic} partition {partition_id} (scan_low={scan_low}, scan_high={scan_high})"
                ));
            },
        };

        let (msg_partition, msg_offset, candidate) =
            match poll_next(remaining.min(Duration::from_millis(50))) {
                Some(Ok(message)) => message,
                Some(Err(KafkaError::PartitionEOF(p))) if p == partition_id => {
                    return Ok(TailScanResult {
                        candidate: latest,
                        visible_messages,
                    });
                },
                Some(Err(KafkaError::PartitionEOF(_))) => continue,
                Some(Err(error)) => {
                    return Err(format!(
                        "Kafka poll error while scanning startup checkpoint for topic {topic} \
                         partition {partition_id}: {error}"
                    ));
                },
                None => continue,
            };

        if msg_partition != partition_id || msg_offset < scan_low {
            continue;
        }

        if msg_offset >= scan_high {
            return Ok(TailScanResult {
                candidate: latest,
                visible_messages,
            });
        }

        visible_messages += 1;

        if let Some(candidate) = candidate {
            latest = Some(candidate);
        }
    }
}

fn parse_last_committed_payload(payload: &[u8]) -> Option<LastCommitted> {
    serde_json::from_slice::<TransactionSlotCommitEvent>(payload)
        .ok()
        .map(|e| LastCommitted { slot: e.slot })
        .or_else(|| {
            serde_json::from_slice::<serde_json::Value>(payload)
                .ok()
                .and_then(|v| v.get("slot")?.as_u64())
                .map(|slot| LastCommitted { slot })
        })
}

fn parse_last_committed_candidate(
    message_offset: i64,
    payload: &[u8],
) -> Option<LastCommittedCandidate> {
    parse_last_committed_payload(payload).map(|commit| LastCommittedCandidate {
        slot: commit.slot,
        offset: message_offset,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_last_committed_payload_reads_transaction_commit_event() {
        let payload = br#"{"slot":42,"blockhash":"abc","transaction_count":1,"decoded_instruction_count":1,"decode_filtered_instruction_count":0,"decode_error_instruction_count":0,"fallback_instruction_count":0,"transaction_status_failed_count":0,"transaction_status_succeeded_count":1}"#;

        let parsed = parse_last_committed_payload(payload);

        assert!(matches!(parsed, Some(LastCommitted { slot: 42 })));
    }

    #[test]
    fn parse_last_committed_payload_falls_back_to_generic_slot_json() {
        let payload = br#"{"slot":99,"marker_type":"Watermark"}"#;

        let parsed = parse_last_committed_payload(payload);

        assert!(matches!(parsed, Some(LastCommitted { slot: 99 })));
    }

    #[test]
    fn parse_last_committed_candidate_preserves_message_offset() {
        let payload = br#"{"slot":101}"#;

        let parsed = parse_last_committed_candidate(42, payload);

        assert_eq!(
            parsed,
            Some(LastCommittedCandidate {
                slot: 101,
                offset: 42,
            })
        );
    }

    #[test]
    fn startup_scan_low_offset_uses_tail_bound_when_range_is_large() {
        assert_eq!(startup_scan_low_offset(0, 1_000), 744);
    }

    #[test]
    fn startup_scan_low_offset_keeps_low_watermark_when_range_is_small() {
        assert_eq!(startup_scan_low_offset(100, 150), 100);
    }

    #[test]
    fn scan_partition_messages_returns_latest_on_matching_partition_eof() {
        let mut events = vec![
            Some(Ok((
                0,
                5,
                Some(LastCommittedCandidate {
                    slot: 42,
                    offset: 5,
                }),
            ))),
            Some(Err(KafkaError::PartitionEOF(1))),
            Some(Ok((
                0,
                6,
                Some(LastCommittedCandidate {
                    slot: 43,
                    offset: 6,
                }),
            ))),
            Some(Err(KafkaError::PartitionEOF(0))),
        ]
        .into_iter();

        let result = scan_partition_messages(
            "transaction.slots",
            0,
            0,
            10,
            Duration::from_secs(5),
            |_| events.next().flatten(),
        )
        .expect("should finish on partition EOF");

        assert_eq!(result, TailScanResult {
            candidate: Some(LastCommittedCandidate {
                slot: 43,
                offset: 6,
            }),
            visible_messages: 2,
        });
    }

    #[test]
    fn scan_partition_messages_fails_immediately_on_non_eof_poll_error() {
        let mut calls = 0usize;

        let err = scan_partition_messages(
            "transaction.slots",
            0,
            0,
            10,
            Duration::from_secs(5),
            |_| {
                calls += 1;
                Some(Err(KafkaError::MessageConsumption(
                    rdkafka::types::RDKafkaErrorCode::UnknownTopicOrPartition,
                )))
            },
        )
        .unwrap_err();

        assert_eq!(calls, 1, "non-EOF poll error must abort immediately");
        assert!(err.contains("Kafka poll error"), "{err}");
    }

    #[test]
    fn scan_partition_messages_errors_when_deadline_expires_before_eof() {
        let mut sent_once = false;

        let err = scan_partition_messages(
            "transaction.slots",
            0,
            0,
            10,
            Duration::from_millis(20),
            |_| {
                if !sent_once {
                    sent_once = true;
                    return Some(Ok((
                        0,
                        1,
                        Some(LastCommittedCandidate {
                            slot: 10,
                            offset: 1,
                        }),
                    )));
                }
                std::thread::sleep(Duration::from_millis(5));
                None
            },
        )
        .unwrap_err();

        assert!(err.contains("Timed out waiting for EOF"), "{err}");
    }

    #[test]
    fn read_last_slot_rejects_incomplete_credentials() {
        let config = KafkaSinkConfig {
            brokers: "127.0.0.1:1".to_string(),
            sasl_username: Some("only-user".into()),
            sasl_password: None,
            ..Default::default()
        };

        let err = read_last_committed_transaction_block(&config).unwrap_err();

        assert!(err.contains("KAFKA_SASL_PASSWORD is missing"), "{err}");
    }

    #[test]
    fn resolve_partition_scan_returns_none_when_full_scan_sees_zero_visible_messages() {
        let result = resolve_partition_scan("transaction.slots", 0, 0, 4, 0, TailScanResult {
            candidate: None,
            visible_messages: 0,
        })
        .expect("scan_low == low with 0 visible messages should return Ok(None)");
        assert_eq!(result, None);

        let err_truncated =
            resolve_partition_scan("transaction.slots", 0, 0, 1_000, 744, TailScanResult {
                candidate: None,
                visible_messages: 0,
            })
            .unwrap_err();
        assert!(
            err_truncated.contains("scan limit reached before finding a checkpoint"),
            "{err_truncated}"
        );

        let err_unparseable =
            resolve_partition_scan("transaction.slots", 0, 0, 4, 0, TailScanResult {
                candidate: None,
                visible_messages: 2,
            })
            .unwrap_err();
        assert!(
            err_unparseable.contains("no parseable checkpoint record found"),
            "{err_unparseable}"
        );
    }

    #[tokio::test]
    async fn read_last_slot_completes_promptly_on_partition_eof() {
        use rdkafka::{
            mocking::MockCluster,
            producer::{DefaultProducerContext, FutureRecord},
        };

        let cluster = MockCluster::<DefaultProducerContext>::new(1).expect("mock cluster");
        cluster
            .create_topic("transaction.slots", 1, 1)
            .expect("create topic");

        let config = KafkaSinkConfig {
            brokers: cluster.bootstrap_servers(),
            ..Default::default()
        };

        let producer = crate::create_producer(&config);
        producer
            .send(
                FutureRecord::to("transaction.slots")
                    .key("42")
                    .payload(r#"{"slot":42}"#),
                Duration::from_secs(5),
            )
            .await
            .expect("produce record");

        let started = Instant::now();
        let last = read_last_committed_transaction_block(&config)
            .expect("should read committed slot")
            .expect("should find slot 42");

        assert_eq!(last.slot, 42);
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "EOF scan should not wait for full 5s deadline (took {:?})",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn read_last_slot_errors_on_unparseable_committed_record() {
        use rdkafka::{
            mocking::MockCluster,
            producer::{DefaultProducerContext, FutureRecord},
        };

        let cluster = MockCluster::<DefaultProducerContext>::new(1).expect("mock cluster");
        cluster
            .create_topic("transaction.slots", 1, 1)
            .expect("create topic");

        let config = KafkaSinkConfig {
            brokers: cluster.bootstrap_servers(),
            ..Default::default()
        };

        let producer = crate::create_producer(&config);
        producer
            .send(
                FutureRecord::to("transaction.slots")
                    .key("bad")
                    .payload("not-json"),
                Duration::from_secs(5),
            )
            .await
            .expect("produce record");

        let err = read_last_committed_transaction_block(&config).unwrap_err();

        assert!(
            err.contains("no parseable checkpoint record found"),
            "{err}"
        );
    }
}
