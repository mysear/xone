package config

import "testing"

func TestRouterViewBudgetRequiresCompleteConsistentLimits(t *testing.T) {
	cfg := solanaProfileRouterConfig(t).Config
	if err := cfg.Validate("dex-router"); err != nil {
		t.Fatal(err)
	}
	for _, budget := range []*QuoteViewBudget{
		nil, {0, 1, 1, 1}, {1, 1, 0, 1}, {2, 1, 1, 1}, {1, 1, 2, 1},
	} {
		cfg.API.QuoteViewBudget = budget
		if err := cfg.Validate("dex-router"); err == nil {
			t.Fatalf("accepted invalid budget %+v", budget)
		}
	}
}
