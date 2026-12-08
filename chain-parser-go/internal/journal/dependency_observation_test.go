package journal

import (
	"context"
	"errors"
	"slices"
	"testing"

	"github.com/twmb/franz-go/pkg/kmsg"
)

type dependencyRequestFunc func(context.Context, kmsg.Request) (kmsg.Response, error)

func (f dependencyRequestFunc) Request(ctx context.Context, req kmsg.Request) (kmsg.Response, error) {
	return f(ctx, req)
}

func dependencyMetadata(topic string, topicID [16]byte) *kmsg.MetadataResponse {
	cluster := "gn1i4BkYQOG4g5Vd58EtLw"
	return &kmsg.MetadataResponse{ClusterID: &cluster, Brokers: []kmsg.MetadataResponseBroker{
		{NodeID: 1}, {NodeID: 2}, {NodeID: 3},
	}, Topics: []kmsg.MetadataResponseTopic{{Topic: &topic, TopicID: topicID, Partitions: []kmsg.MetadataResponseTopicPartition{{
		Partition: 0, Leader: 1, LeaderEpoch: 9, Replicas: []int32{3, 1, 4, 2}, ISR: []int32{3, 1}, OfflineReplicas: []int32{4},
	}}}}}
}

func dependencyTopicConfig(topic, value string, source kmsg.ConfigSource) *kmsg.DescribeConfigsResponse {
	return &kmsg.DescribeConfigsResponse{Resources: []kmsg.DescribeConfigsResponseResource{{
		ResourceName: topic, ResourceType: kmsg.ConfigResourceTypeTopic,
		Configs: []kmsg.DescribeConfigsResponseResourceConfig{{Name: minISRConfig, Value: &value, Source: source}},
	}}}
}

func TestObserveKafkaDependencyBracketsLeaderEffectiveSetting(t *testing.T) {
	const topic = "test.parser-native-dependency"
	id := [16]byte{1, 12, 99}
	responses := []*kmsg.MetadataResponse{dependencyMetadata(topic, id), dependencyMetadata(topic, id)}
	responses[1].Topics[0].Partitions[0].Replicas = []int32{1, 2, 3, 4}
	responses[1].Topics[0].Partitions[0].ISR = []int32{1, 3}
	metadataRequests, configRequests := 0, 0
	metadata := dependencyRequestFunc(func(_ context.Context, req kmsg.Request) (kmsg.Response, error) {
		q, ok := req.(*kmsg.MetadataRequest)
		if !ok || q.AllowAutoTopicCreation || len(q.Topics) != 1 || q.Topics[0].Topic == nil || *q.Topics[0].Topic != topic {
			t.Fatalf("unexpected metadata request: %v", req)
		}
		if metadataRequests > 1 || metadataRequests != configRequests {
			t.Fatal("metadata did not bracket the config observation")
		}
		resp := responses[metadataRequests]
		metadataRequests++
		return resp, nil
	})
	got, err := observeKafkaDependency(context.Background(), topic, id, metadata, func(leader int32) kmsg.Requestor {
		if leader != 1 || metadataRequests != 1 {
			t.Fatal("effective setting was not targeted to the observed leader")
		}
		return dependencyRequestFunc(func(_ context.Context, req kmsg.Request) (kmsg.Response, error) {
			q, ok := req.(*kmsg.DescribeConfigsRequest)
			if !ok || len(q.Resources) != 1 || q.Resources[0].ResourceName != topic ||
				q.Resources[0].ResourceType != kmsg.ConfigResourceTypeTopic || !slices.Equal(q.Resources[0].ConfigNames, []string{minISRConfig}) {
				t.Fatalf("unexpected config request: %v", req)
			}
			configRequests++
			return dependencyTopicConfig(topic, "2", kmsg.ConfigSourceStaticBrokerConfig), nil
		})
	})
	if err != nil || metadataRequests != 2 || configRequests != 1 || got.ClusterID != *responses[0].ClusterID ||
		got.TopicID != "010c6300000000000000000000000000" || got.Partition != 0 || got.LeaderID != 1 || got.LeaderEpoch != 9 ||
		!slices.Equal(got.Replicas, []int32{1, 2, 3, 4}) || !slices.Equal(got.ISR, []int32{1, 3}) ||
		!slices.Equal(got.OfflineReplicas, []int32{4}) || got.MinISR != 2 {
		t.Fatalf("observation %+v, metadata=%d config=%d err=%v", got, metadataRequests, configRequests, err)
	}
}

func TestObserveKafkaDependencyRejectsIdentityAndHealthChanges(t *testing.T) {
	const topic = "test.parser-native-dependency"
	id := [16]byte{1}
	cases := []struct {
		name   string
		change func(*kmsg.MetadataResponse)
		code   string
	}{
		{"topic replaced", func(r *kmsg.MetadataResponse) { r.Topics[0].TopicID = [16]byte{2} }, "KAFKA_TOPIC_ID_CHANGED"},
		{"cluster changed", func(r *kmsg.MetadataResponse) { *r.ClusterID = "another-cluster" }, "KAFKA_DEPENDENCY_METADATA_CHANGED"},
		{"leader epoch moved", func(r *kmsg.MetadataResponse) { r.Topics[0].Partitions[0].LeaderEpoch++ }, "KAFKA_DEPENDENCY_METADATA_CHANGED"},
		{"ISR fell", func(r *kmsg.MetadataResponse) { r.Topics[0].Partitions[0].ISR = []int32{1} }, "KAFKA_DEPENDENCY_METADATA_CHANGED"},
		{"ISR offline overlap", func(r *kmsg.MetadataResponse) { r.Topics[0].Partitions[0].OfflineReplicas = []int32{3, 4} }, "KAFKA_DEPENDENCY_METADATA"},
		{"replica not reconciled", func(r *kmsg.MetadataResponse) { r.Topics[0].Partitions[0].OfflineReplicas = nil }, "KAFKA_DEPENDENCY_METADATA"},
		{"duplicate replica", func(r *kmsg.MetadataResponse) { r.Topics[0].Partitions[0].Replicas = []int32{1, 2, 3, 4, 4} }, "KAFKA_DEPENDENCY_METADATA"},
		{"wrong partition", func(r *kmsg.MetadataResponse) { r.Topics[0].Partitions[0].Partition = 1 }, "KAFKA_DEPENDENCY_METADATA"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			requests := 0
			metadata := dependencyRequestFunc(func(_ context.Context, _ kmsg.Request) (kmsg.Response, error) {
				requests++
				resp := dependencyMetadata(topic, id)
				if requests == 2 {
					tc.change(resp)
				}
				return resp, nil
			})
			_, err := observeKafkaDependency(context.Background(), topic, id, metadata, func(int32) kmsg.Requestor {
				return dependencyRequestFunc(func(_ context.Context, _ kmsg.Request) (kmsg.Response, error) {
					return dependencyTopicConfig(topic, "2", kmsg.ConfigSourceDynamicTopicConfig), nil
				})
			})
			if requests != 2 || err == nil || err.Error() != tc.code {
				t.Fatalf("metadata requests %d, error: %v", requests, err)
			}
		})
	}
}

func TestKafkaDependencyUnavailableConfigurationAndTransport(t *testing.T) {
	const topic = "test.parser-native-dependency"
	for _, response := range []*kmsg.DescribeConfigsResponse{
		nil,
		dependencyTopicConfig("different.topic", "2", kmsg.ConfigSourceDefaultConfig),
		dependencyTopicConfig(topic, "0", kmsg.ConfigSourceDefaultConfig),
		dependencyTopicConfig(topic, "2", kmsg.ConfigSourceUnknown),
	} {
		if _, err := decodeKafkaDependencyMinISR(response, topic); err == nil || err.Error() != "KAFKA_DEPENDENCY_CONFIG" {
			t.Fatalf("unauditable configuration accepted: %v", err)
		}
	}
	// An unattainable configured minimum is valid evidence of no write capacity.
	if min, err := decodeKafkaDependencyMinISR(dependencyTopicConfig(topic, "5", kmsg.ConfigSourceDynamicTopicConfig), topic); min != 5 || err != nil {
		t.Fatalf("effective minimum: %d %v", min, err)
	}
	upstream := dependencyRequestFunc(func(_ context.Context, _ kmsg.Request) (kmsg.Response, error) {
		return nil, errors.New("raw broker error with private endpoint")
	})
	for _, tc := range []struct {
		id   [16]byte
		code string
	}{{id: [16]byte{1}, code: "KAFKA_DEPENDENCY_METADATA"}, {code: "KAFKA_TOPIC_ID_REQUIRED"}} {
		_, err := observeKafkaDependency(context.Background(), topic, tc.id, upstream, nil)
		if err == nil || err.Error() != tc.code {
			t.Fatalf("unexpected metadata error: %v", err)
		}
	}
}
