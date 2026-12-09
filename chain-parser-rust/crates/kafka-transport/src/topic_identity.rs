use rdkafka::{
    bindings as kafka,
    client::{Client, ClientContext},
    Offset, TopicPartitionList,
};
use std::{
    ffi::{CStr, CString},
    ptr::NonNull,
    time::Duration,
};
use xone_domain::{err, Result};

struct Native<T> {
    pointer: NonNull<T>,
    destroy: unsafe extern "C" fn(*mut T),
}

impl<T> Native<T> {
    fn new(pointer: *mut T, destroy: unsafe extern "C" fn(*mut T)) -> Option<Self> {
        Some(Self {
            pointer: NonNull::new(pointer)?,
            destroy,
        })
    }

    fn as_ptr(&self) -> *mut T {
        self.pointer.as_ptr()
    }
}

impl<T> Drop for Native<T> {
    fn drop(&mut self) {
        // Each constructor transfers a single native handle with its matching destructor.
        unsafe { (self.destroy)(self.as_ptr()) }
    }
}

pub(crate) fn validate(topic_id: &str) -> Result<()> {
    if topic_id.len() != 32
        || !topic_id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !topic_id.bytes().any(|b| b != b'0')
    {
        return Err(err("KAFKA_TOPIC_ID_INVALID"));
    }
    Ok(())
}

fn metadata_error(code: kafka::rd_kafka_resp_err_t) -> xone_domain::Error {
    match code {
        kafka::rd_kafka_resp_err_t::RD_KAFKA_RESP_ERR__UNSUPPORTED_FEATURE
        | kafka::rd_kafka_resp_err_t::RD_KAFKA_RESP_ERR_UNSUPPORTED_VERSION => {
            err("KAFKA_TOPIC_ID_UNAVAILABLE")
        }
        kafka::rd_kafka_resp_err_t::RD_KAFKA_RESP_ERR__TIMED_OUT
        | kafka::rd_kafka_resp_err_t::RD_KAFKA_RESP_ERR_REQUEST_TIMED_OUT => {
            err("KAFKA_TOPIC_ID_DEADLINE")
        }
        _ => err("KAFKA_TOPIC_ID_METADATA"),
    }
}

pub(crate) fn verify<C: ClientContext>(
    client: &Client<C>,
    topic: &str,
    expected: &str,
    timeout: Duration,
) -> Result<()> {
    if describe(client, topic, timeout)? != expected {
        return Err(err("KAFKA_TOPIC_ID_CHANGED"));
    }
    Ok(())
}

/// Read the leader's native ListOffsets result. The legacy watermark query
/// has no isolation argument and cannot establish the last stable offset.
pub(crate) fn list_offset<C: ClientContext>(
    client: &Client<C>,
    topic: &str,
    which: Offset,
    isolation: kafka::rd_kafka_IsolationLevel_t,
    timeout: Duration,
) -> Result<(i64, Option<i32>)> {
    let mut request = TopicPartitionList::new();
    request
        .add_partition_offset(topic, 0, which)
        .map_err(|_| err("KAFKA_WATERMARKS"))?;
    let name = CString::new(topic).map_err(|_| err("KAFKA_TOPIC_CONFIG"))?;
    let timeout_ms =
        i32::try_from(timeout.as_millis().max(1)).map_err(|_| err("KAFKA_WATERMARKS"))?;
    let native = client.native_ptr();
    let no_error = kafka::rd_kafka_resp_err_t::RD_KAFKA_RESP_ERR_NO_ERROR;
    // The queue owns the response event; its result and partition pointers
    // remain borrowed until the numeric offset has been copied.
    unsafe {
        let queue = Native::new(
            kafka::rd_kafka_queue_new(native),
            kafka::rd_kafka_queue_destroy,
        )
        .ok_or_else(|| err("KAFKA_WATERMARKS"))?;
        let options = Native::new(
            kafka::rd_kafka_AdminOptions_new(
                native,
                kafka::rd_kafka_admin_op_t::RD_KAFKA_ADMIN_OP_LISTOFFSETS,
            ),
            kafka::rd_kafka_AdminOptions_destroy,
        )
        .ok_or_else(|| err("KAFKA_WATERMARKS"))?;
        let mut ignored = [0; 128];
        if kafka::rd_kafka_AdminOptions_set_request_timeout(
            options.as_ptr(),
            timeout_ms,
            ignored.as_mut_ptr(),
            ignored.len(),
        ) != no_error
        {
            return Err(err("KAFKA_WATERMARKS"));
        }
        let isolation_error = Native::new(
            kafka::rd_kafka_AdminOptions_set_isolation_level(options.as_ptr(), isolation),
            kafka::rd_kafka_error_destroy,
        );
        if isolation_error.is_some() {
            return Err(err("KAFKA_WATERMARKS"));
        }
        kafka::rd_kafka_ListOffsets(native, request.ptr(), options.as_ptr(), queue.as_ptr());
        let event = Native::new(
            kafka::rd_kafka_queue_poll(queue.as_ptr(), timeout_ms),
            kafka::rd_kafka_event_destroy,
        )
        .ok_or_else(|| err("KAFKA_WATERMARKS"))?;
        if kafka::rd_kafka_event_error(event.as_ptr()) != no_error {
            return Err(err("KAFKA_WATERMARKS"));
        }
        let response = kafka::rd_kafka_event_ListOffsets_result(event.as_ptr());
        if response.is_null() {
            return Err(err("KAFKA_WATERMARKS"));
        }
        let mut count = 0;
        let results = kafka::rd_kafka_ListOffsets_result_infos(response, &mut count);
        if count != 1 || results.is_null() || (*results).is_null() {
            return Err(err("KAFKA_WATERMARKS"));
        }
        let partition = kafka::rd_kafka_ListOffsetsResultInfo_topic_partition(*results);
        let row = partition.as_ref().ok_or_else(|| err("KAFKA_WATERMARKS"))?;
        if row.err != no_error
            || row.topic.is_null()
            || CStr::from_ptr(row.topic) != name.as_c_str()
            || row.partition != 0
            || row.offset < 0
        {
            return Err(err("KAFKA_WATERMARKS"));
        }
        let epoch = kafka::rd_kafka_topic_partition_get_leader_epoch(partition);
        Ok((row.offset, (epoch >= 0).then_some(epoch)))
    }
}

pub(crate) fn describe<C: ClientContext>(
    client: &Client<C>,
    topic: &str,
    timeout: Duration,
) -> Result<String> {
    let topic = CString::new(topic).map_err(|_| err("KAFKA_TOPIC_CONFIG"))?;
    if timeout.is_zero() {
        return Err(err("KAFKA_TOPIC_ID_DEADLINE"));
    }
    let timeout_ms =
        i32::try_from(timeout.as_millis().max(1)).map_err(|_| err("KAFKA_TOPIC_ID_DEADLINE"))?;
    let no_error = kafka::rd_kafka_resp_err_t::RD_KAFKA_RESP_ERR_NO_ERROR;
    let native = client.native_ptr();

    // Use a private response queue on the configured client. Result pointers
    // borrow the event, which stays alive until the UUID has been copied.
    unsafe {
        let queue = Native::new(
            kafka::rd_kafka_queue_new(native),
            kafka::rd_kafka_queue_destroy,
        )
        .ok_or_else(|| err("KAFKA_TOPIC_ID_METADATA"))?;
        let mut name = topic.as_ptr();
        let topics = Native::new(
            kafka::rd_kafka_TopicCollection_of_topic_names(&mut name, 1),
            kafka::rd_kafka_TopicCollection_destroy,
        )
        .ok_or_else(|| err("KAFKA_TOPIC_ID_METADATA"))?;
        let options = Native::new(
            kafka::rd_kafka_AdminOptions_new(
                native,
                kafka::rd_kafka_admin_op_t::RD_KAFKA_ADMIN_OP_DESCRIBETOPICS,
            ),
            kafka::rd_kafka_AdminOptions_destroy,
        )
        .ok_or_else(|| err("KAFKA_TOPIC_ID_METADATA"))?;
        let mut ignored = [0; 128];
        if kafka::rd_kafka_AdminOptions_set_request_timeout(
            options.as_ptr(),
            timeout_ms,
            ignored.as_mut_ptr(),
            ignored.len(),
        ) != no_error
        {
            return Err(err("KAFKA_TOPIC_ID_METADATA"));
        }
        kafka::rd_kafka_DescribeTopics(native, topics.as_ptr(), options.as_ptr(), queue.as_ptr());
        let event = Native::new(
            kafka::rd_kafka_queue_poll(queue.as_ptr(), timeout_ms),
            kafka::rd_kafka_event_destroy,
        )
        .ok_or_else(|| err("KAFKA_TOPIC_ID_DEADLINE"))?;
        let code = kafka::rd_kafka_event_error(event.as_ptr());
        if code != no_error {
            return Err(metadata_error(code));
        }
        let response = kafka::rd_kafka_event_DescribeTopics_result(event.as_ptr());
        if response.is_null() {
            return Err(err("KAFKA_TOPIC_ID_METADATA"));
        }
        let mut count = 0;
        let descriptions = kafka::rd_kafka_DescribeTopics_result_topics(response, &mut count);
        if count != 1 || descriptions.is_null() || (*descriptions).is_null() {
            return Err(err("KAFKA_TOPIC_ID_METADATA"));
        }
        let description = *descriptions;
        let topic_error = kafka::rd_kafka_TopicDescription_error(description);
        let name = kafka::rd_kafka_TopicDescription_name(description);
        if !topic_error.is_null() {
            let code = kafka::rd_kafka_error_code(topic_error);
            if code != no_error {
                return Err(metadata_error(code));
            }
        }
        if name.is_null() || CStr::from_ptr(name) != topic.as_c_str() {
            return Err(err("KAFKA_TOPIC_ID_METADATA"));
        }
        let partitions = kafka::rd_kafka_TopicDescription_partitions(description, &mut count);
        if count != 1
            || partitions.is_null()
            || (*partitions).is_null()
            || kafka::rd_kafka_TopicPartitionInfo_partition(*partitions) != 0
        {
            return Err(err("KAFKA_TOPIC_PARTITIONS"));
        }
        let uuid = kafka::rd_kafka_TopicDescription_topic_id(description);
        if uuid.is_null() {
            return Err(err("KAFKA_TOPIC_ID_UNAVAILABLE"));
        }
        let most = kafka::rd_kafka_Uuid_most_significant_bits(uuid) as u64;
        let least = kafka::rd_kafka_Uuid_least_significant_bits(uuid) as u64;
        if most == 0 && least == 0 {
            return Err(err("KAFKA_TOPIC_ID_UNAVAILABLE"));
        }
        Ok(format!("{most:016x}{least:016x}"))
    }
}

#[test]
fn topic_id_requires_nonzero_lowercase_kafka_uuid() {
    assert!(validate("9b156f7a6614474a994d0e08a9c32902").is_ok());
    for invalid in [
        "",
        "00000000000000000000000000000000",
        "9B156F7A6614474A994D0E08A9C32902",
        "9b156f7a-6614-474a-994d-0e08a9c32902",
    ] {
        assert!(validate(invalid).is_err());
    }
}

#[test]
#[ignore = "requires an isolated Kafka broker and an independently observed topic UUID"]
fn native_topic_id_matches_broker() {
    use rdkafka::producer::{BaseProducer, Producer};

    let broker = std::env::var("XONE_AUTHORITY_TEST_BROKER").unwrap();
    let topic = std::env::var("XONE_AUTHORITY_TEST_TOPIC").unwrap();
    let expected = std::env::var("XONE_AUTHORITY_TEST_TOPIC_ID").unwrap();
    let client: BaseProducer = crate::BrokerConnection::plaintext(&[broker])
        .client_config()
        .set("allow.auto.create.topics", "false")
        .create()
        .unwrap();
    assert_eq!(
        describe(client.client(), &topic, Duration::from_secs(5)).unwrap(),
        expected,
    );
}
