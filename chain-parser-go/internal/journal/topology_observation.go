package journal

import (
	"context"
	"encoding/hex"
	"errors"
	"slices"

	"github.com/twmb/franz-go/pkg/kmsg"
)

type KafkaNodeEndpoint struct {
	ID   int32  `json:"id"`
	Host string `json:"host"`
	Port int32  `json:"port"`
}

type KafkaControllerVoter struct {
	KafkaNodeEndpoint
	DirectoryID        string `json:"directory_id"`
	LogEndOffset       int64  `json:"log_end_offset"`
	LastCaughtUpUnixMS int64  `json:"last_caught_up_unix_ms"`
}

type KafkaQuorumObservation struct {
	LeaderID      int32                  `json:"leader_id"`
	LeaderEpoch   int32                  `json:"leader_epoch"`
	HighWatermark int64                  `json:"high_watermark"`
	Voters        []KafkaControllerVoter `json:"voters"`
}

type KafkaTopologyObservation struct {
	Partition KafkaDependencyObservation `json:"partition"`
	Brokers   []KafkaNodeEndpoint        `json:"brokers"`
	Quorum    KafkaQuorumObservation     `json:"quorum"`
}

// ObserveTopology uses the same authenticated broker connection and requires
// native endpoint discovery for every KRaft voter (DescribeQuorum v2).
func (r *Reader) ObserveTopology(ctx context.Context, controllerListener string) (KafkaTopologyObservation, error) {
	var result KafkaTopologyObservation
	state, err := r.ObserveDependency(ctx)
	if err != nil {
		return result, err
	}
	result.Partition = state
	broker := r.k.client.Broker(int(state.LeaderID))
	metadata := kmsg.NewPtrMetadataRequest()
	metadata.AllowAutoTopicCreation = false
	metadata.Topics = []kmsg.MetadataRequestTopic{{Topic: &r.k.Topic}}
	response, err := metadata.RequestWith(ctx, broker)
	if err != nil {
		return result, dependencyRequestError(ctx, "KAFKA_TOPOLOGY_METADATA")
	}
	check, err := decodeKafkaDependencyMetadata(response, r.k.Topic, r.k.topicID)
	if err != nil {
		return result, err
	}
	if state.ClusterID != check.ClusterID || state.LeaderID != check.LeaderID || state.LeaderEpoch != check.LeaderEpoch ||
		!slices.Equal(state.Replicas, check.Replicas) || !slices.Equal(state.ISR, check.ISR) ||
		!slices.Equal(state.OfflineReplicas, check.OfflineReplicas) || len(response.Brokers) > 4096 {
		return result, errors.New("KAFKA_TOPOLOGY_CHANGED")
	}
	for _, row := range response.Brokers {
		if row.Host == "" || len(row.Host) > 253 || row.Port <= 0 || row.Port > 65535 {
			return result, errors.New("KAFKA_TOPOLOGY_METADATA")
		}
		result.Brokers = append(result.Brokers, KafkaNodeEndpoint{ID: row.NodeID, Host: row.Host, Port: row.Port})
	}
	slices.SortFunc(result.Brokers, func(left, right KafkaNodeEndpoint) int { return int(left.ID) - int(right.ID) })
	request := kmsg.NewPtrDescribeQuorumRequest()
	request.Topics = []kmsg.DescribeQuorumRequestTopic{{Topic: "__cluster_metadata", Partitions: []kmsg.DescribeQuorumRequestTopicPartition{{Partition: 0}}}}
	quorum, err := request.RequestWith(ctx, broker)
	if err != nil {
		return result, dependencyRequestError(ctx, "KAFKA_TOPOLOGY_QUORUM")
	}
	result.Quorum, err = decodeKafkaQuorum(quorum, controllerListener)
	return result, err
}

func decodeKafkaQuorum(response *kmsg.DescribeQuorumResponse, listener string) (KafkaQuorumObservation, error) {
	var result KafkaQuorumObservation
	invalid := errors.New("KAFKA_TOPOLOGY_QUORUM")
	if response == nil || response.Version != 2 || response.ErrorCode != 0 || len(response.Topics) != 1 ||
		response.Topics[0].Topic != "__cluster_metadata" || len(response.Topics[0].Partitions) != 1 {
		return result, invalid
	}
	row := response.Topics[0].Partitions[0]
	if row.Partition != 0 || row.ErrorCode != 0 || row.LeaderID < 0 || row.LeaderEpoch < 0 ||
		row.HighWatermark < 0 || len(row.CurrentVoters) == 0 || len(row.CurrentVoters) > 64 || len(response.Nodes) > 4096 {
		return result, invalid
	}
	nodes := make(map[int32][]kmsg.DescribeQuorumResponseNodeListener, len(response.Nodes))
	for _, node := range response.Nodes {
		if _, ok := nodes[node.NodeID]; ok || node.NodeID < 0 {
			return result, invalid
		}
		nodes[node.NodeID] = node.Listeners
	}
	result.LeaderID, result.LeaderEpoch, result.HighWatermark = row.LeaderID, row.LeaderEpoch, row.HighWatermark
	seen := make(map[int32]bool, len(row.CurrentVoters))
	for _, voter := range row.CurrentVoters {
		if seen[voter.ReplicaID] || voter.ReplicaID < 0 || voter.LogEndOffset < -1 || voter.LastCaughtUpTimestamp < -1 {
			return result, invalid
		}
		seen[voter.ReplicaID] = true
		var chosen KafkaNodeEndpoint
		for _, address := range nodes[voter.ReplicaID] {
			if address.Name == listener {
				if chosen.Port > 0 || address.Host == "" || len(address.Host) > 253 || address.Port == 0 {
					return result, invalid
				}
				chosen = KafkaNodeEndpoint{ID: voter.ReplicaID, Host: address.Host, Port: int32(address.Port)}
			}
		}
		if chosen.Port == 0 {
			return result, errors.New("KAFKA_TOPOLOGY_VOTER_ENDPOINT_MISSING")
		}
		result.Voters = append(result.Voters, KafkaControllerVoter{
			KafkaNodeEndpoint: chosen, DirectoryID: hex.EncodeToString(voter.ReplicaDirectoryID[:]),
			LogEndOffset: voter.LogEndOffset, LastCaughtUpUnixMS: voter.LastCaughtUpTimestamp,
		})
	}
	if !seen[row.LeaderID] {
		return result, invalid
	}
	slices.SortFunc(result.Voters, func(left, right KafkaControllerVoter) int { return int(left.ID) - int(right.ID) })
	return result, nil
}
