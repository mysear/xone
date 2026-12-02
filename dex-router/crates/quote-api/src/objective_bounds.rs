use serde_json::{json, Value};
use xone_domain::Result;
use xone_optimizer::constant_product_bound::{Bound, GraphBound, Objective, PoolIndex};
use xone_routing::{Budget, Edge, SearchControl};
use xone_state_replica::QuoteView;

pub(super) struct QuoteBounds {
    retained: Option<Bound>,
    graph: Option<GraphBound>,
}

impl QuoteBounds {
    pub(super) fn publish(self, quality: &mut Value) {
        if let Some(bound) = self.retained {
            quality["objectiveBound"] = json!(bound);
        }
        if let Some(bound) = self.graph {
            quality["graphObjectiveBound"] = json!(bound);
        }
    }
}

pub(super) fn evaluate<'a>(
    view: &QuoteView,
    endpoints: (&str, &str),
    paths: impl IntoIterator<Item = &'a [Edge]>,
    objective: Objective<'_>,
    truncated: Option<(Budget, SearchControl<'_>)>,
) -> Result<QuoteBounds> {
    let Some(index) = PoolIndex::new(&view.pools) else {
        return Ok(QuoteBounds {
            retained: None,
            graph: None,
        });
    };
    let retained = index.evaluate(paths, objective)?;
    let graph = match truncated {
        Some((budget, control)) if retained.is_some() => {
            index.evaluate_graph(&view.graph, endpoints, budget, control, objective)?
        }
        _ => None,
    };
    Ok(QuoteBounds { retained, graph })
}
