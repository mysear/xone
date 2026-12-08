package journal

import (
	"testing"

	"github.com/twmb/franz-go/pkg/kmsg"
)

func TestDecodeKafkaQuorumRequiresNativeVoterEndpoints(t *testing.T) {
	response := &kmsg.DescribeQuorumResponse{
		Version: 2,
		Topics: []kmsg.DescribeQuorumResponseTopic{{
			Topic: "__cluster_metadata", Partitions: []kmsg.DescribeQuorumResponseTopicPartition{{
				Partition: 0, LeaderID: 22, LeaderEpoch: 4, HighWatermark: 99,
				CurrentVoters: []kmsg.DescribeQuorumResponseTopicPartitionReplicaState{
					{ReplicaID: 22, ReplicaDirectoryID: [16]byte{2}, LogEndOffset: 99, LastCaughtUpTimestamp: -1},
					{ReplicaID: 21, ReplicaDirectoryID: [16]byte{1}, LogEndOffset: 96, LastCaughtUpTimestamp: 5},
				},
			}},
		}},
		Nodes: []kmsg.DescribeQuorumResponseNode{
			{NodeID: 21, Listeners: []kmsg.DescribeQuorumResponseNodeListener{{Name: "CONTROLLER", Host: "10.1.0.20", Port: 9093}}},
			{NodeID: 22, Listeners: []kmsg.DescribeQuorumResponseNodeListener{{Name: "CONTROLLER", Host: "10.2.0.20", Port: 9093}}},
		},
	}
	actual, err := decodeKafkaQuorum(response, "CONTROLLER")
	if err != nil || actual.LeaderID != 22 || actual.LeaderEpoch != 4 || actual.HighWatermark != 99 ||
		len(actual.Voters) != 2 || actual.Voters[0].ID != 21 || actual.Voters[0].Host != "10.1.0.20" ||
		actual.Voters[0].LogEndOffset != 96 || actual.Voters[0].LastCaughtUpUnixMS != 5 {
		t.Fatalf("unexpected native KRaft quorum: %+v, error %v", actual, err)
	}
	response.Nodes = response.Nodes[:1]
	if _, err := decodeKafkaQuorum(response, "CONTROLLER"); err == nil || err.Error() != "KAFKA_TOPOLOGY_VOTER_ENDPOINT_MISSING" {
		t.Fatalf("incomplete controller membership was accepted: %v", err)
	}
}
