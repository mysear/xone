package journal

import (
	"context"
	"encoding/hex"
	"errors"
	"slices"
	"strconv"

	"github.com/twmb/franz-go/pkg/kmsg"
)

// KafkaDependencyObservation is the broker's current single journal partition
// and its leader's effective durability setting, observed without editing Kafka.
type KafkaDependencyObservation struct {
	ClusterID       string  `json:"cluster_id"`
	TopicID         string  `json:"topic_id"`
	Partition       int32   `json:"partition"`
	LeaderID        int32   `json:"leader_id"`
	LeaderEpoch     int32   `json:"leader_epoch"`
	Replicas        []int32 `json:"replicas"`
	ISR             []int32 `json:"isr"`
	OfflineReplicas []int32 `json:"offline_replicas"`
	MinISR          int32   `json:"min_isr"`
}

const minISRConfig = "min.insync.replicas"

// ObserveDependency uses the Reader's native topic UUID and TLS client. A
// metadata change across the leader's config read invalidates the observation.
func (r *Reader) ObserveDependency(ctx context.Context) (KafkaDependencyObservation, error) {
	return observeKafkaDependency(ctx, r.k.Topic, r.k.topicID, r.k.client, func(leader int32) kmsg.Requestor {
		return r.k.client.Broker(int(leader))
	})
}

func observeKafkaDependency(ctx context.Context, topic string, topicID [16]byte, metadata kmsg.Requestor,
	leaderClient func(int32) kmsg.Requestor) (KafkaDependencyObservation, error) {
	if topicID == ([16]byte{}) {
		return KafkaDependencyObservation{}, errors.New("KAFKA_TOPIC_ID_REQUIRED")
	}
	observe := func() (KafkaDependencyObservation, error) {
		req := kmsg.NewPtrMetadataRequest()
		req.AllowAutoTopicCreation = false
		req.Topics = []kmsg.MetadataRequestTopic{{Topic: &topic}}
		resp, err := req.RequestWith(ctx, metadata)
		if err != nil {
			return KafkaDependencyObservation{}, dependencyRequestError(ctx, "KAFKA_DEPENDENCY_METADATA")
		}
		return decodeKafkaDependencyMetadata(resp, topic, topicID)
	}
	before, err := observe()
	if err != nil {
		return KafkaDependencyObservation{}, err
	}
	config := kmsg.NewPtrDescribeConfigsRequest()
	config.Resources = []kmsg.DescribeConfigsRequestResource{{ResourceType: kmsg.ConfigResourceTypeTopic,
		ResourceName: topic, ConfigNames: []string{minISRConfig}}}
	resp, err := config.RequestWith(ctx, leaderClient(before.LeaderID))
	if err != nil {
		return KafkaDependencyObservation{}, dependencyRequestError(ctx, "KAFKA_DEPENDENCY_CONFIG")
	}
	minISR, err := decodeKafkaDependencyMinISR(resp, topic)
	if err != nil {
		return KafkaDependencyObservation{}, err
	}
	after, err := observe()
	if err != nil {
		return KafkaDependencyObservation{}, err
	}
	if before.ClusterID != after.ClusterID || before.TopicID != after.TopicID || before.Partition != after.Partition ||
		before.LeaderID != after.LeaderID || before.LeaderEpoch != after.LeaderEpoch || !slices.Equal(before.Replicas, after.Replicas) ||
		!slices.Equal(before.ISR, after.ISR) || !slices.Equal(before.OfflineReplicas, after.OfflineReplicas) {
		return KafkaDependencyObservation{}, errors.New("KAFKA_DEPENDENCY_METADATA_CHANGED")
	}
	after.MinISR = minISR
	return after, nil
}

func dependencyRequestError(ctx context.Context, code string) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	return errors.New(code)
}

func decodeKafkaDependencyMetadata(resp *kmsg.MetadataResponse, name string, expectedID [16]byte) (KafkaDependencyObservation, error) {
	invalid := errors.New("KAFKA_DEPENDENCY_METADATA")
	if resp == nil || resp.ClusterID == nil || !validKafkaClusterID(*resp.ClusterID) || len(resp.Topics) != 1 {
		return KafkaDependencyObservation{}, invalid
	}
	topic := resp.Topics[0]
	if topic.Topic == nil || *topic.Topic != name || topic.ErrorCode != 0 || len(topic.Partitions) != 1 {
		return KafkaDependencyObservation{}, invalid
	}
	if topic.TopicID != expectedID {
		return KafkaDependencyObservation{}, errors.New("KAFKA_TOPIC_ID_CHANGED")
	}
	partition := topic.Partitions[0]
	if partition.Partition != 0 || partition.ErrorCode != 0 || partition.Leader < 0 || partition.LeaderEpoch < 0 {
		return KafkaDependencyObservation{}, invalid
	}
	brokers := make(map[int32]bool, len(resp.Brokers))
	for _, broker := range resp.Brokers {
		if broker.NodeID < 0 || brokers[broker.NodeID] {
			return KafkaDependencyObservation{}, invalid
		}
		brokers[broker.NodeID] = true
	}
	replicas, replicaOK := canonicalKafkaNodes(partition.Replicas)
	isr, syncOK := canonicalKafkaNodes(partition.ISR)
	offline, offlineOK := canonicalKafkaNodes(partition.OfflineReplicas)
	if !replicaOK || !syncOK || !offlineOK || !slices.Contains(isr, partition.Leader) {
		return KafkaDependencyObservation{}, invalid
	}
	for _, node := range isr {
		if !slices.Contains(replicas, node) || slices.Contains(offline, node) || !brokers[node] {
			return KafkaDependencyObservation{}, invalid
		}
	}
	for _, node := range offline {
		if !slices.Contains(replicas, node) {
			return KafkaDependencyObservation{}, invalid
		}
	}
	for _, node := range replicas {
		if !brokers[node] && !slices.Contains(offline, node) {
			return KafkaDependencyObservation{}, invalid
		}
	}
	return KafkaDependencyObservation{
		ClusterID: *resp.ClusterID, TopicID: hex.EncodeToString(topic.TopicID[:]), Partition: partition.Partition,
		LeaderID: partition.Leader, LeaderEpoch: partition.LeaderEpoch, Replicas: replicas, ISR: isr, OfflineReplicas: offline,
	}, nil
}

func validKafkaClusterID(id string) bool {
	if len(id) == 0 || len(id) > 128 {
		return false
	}
	for _, c := range []byte(id) {
		if c < '!' || c > '~' {
			return false
		}
	}
	return true
}

func canonicalKafkaNodes(nodes []int32) ([]int32, bool) {
	ordered := append([]int32{}, nodes...)
	slices.Sort(ordered)
	for index, node := range ordered {
		if node < 0 || index > 0 && node == ordered[index-1] {
			return nil, false
		}
	}
	return ordered, true
}

func decodeKafkaDependencyMinISR(resp *kmsg.DescribeConfigsResponse, topic string) (int32, error) {
	invalid := errors.New("KAFKA_DEPENDENCY_CONFIG")
	if resp == nil || len(resp.Resources) != 1 {
		return 0, invalid
	}
	resource := resp.Resources[0]
	if resource.ResourceType != kmsg.ConfigResourceTypeTopic || resource.ResourceName != topic || resource.ErrorCode != 0 ||
		len(resource.Configs) != 1 {
		return 0, invalid
	}
	entry := resource.Configs[0]
	if entry.Name != minISRConfig || entry.Value == nil || entry.IsSensitive {
		return 0, invalid
	}
	switch entry.Source {
	case kmsg.ConfigSourceDynamicTopicConfig, kmsg.ConfigSourceDynamicBrokerConfig,
		kmsg.ConfigSourceDynamicDefaultBrokerConfig, kmsg.ConfigSourceStaticBrokerConfig, kmsg.ConfigSourceDefaultConfig:
	default:
		return 0, invalid
	}
	minISR, err := strconv.ParseInt(*entry.Value, 10, 32)
	if err != nil || minISR < 1 {
		return 0, invalid
	}
	return int32(minISR), nil
}
