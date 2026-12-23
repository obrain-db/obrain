//! Node scan planning.

use super::{
    Arc, GraphStore, LogicalType, NestedLoopJoinOperator, NodeScanOp, Operator, PhysicalJoinType,
    Result, ScanOperator,
};

impl super::Planner {
    /// Plans a node scan operator.
    pub(super) fn plan_node_scan(
        &self,
        scan: &NodeScanOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // (NATIF-J6) ROUTE ORDER BY <prop> LIMIT k : quand `try_plan_order_by_index`
        // a pose une restriction pour CETTE variable, on ne balaie pas — on emet
        // la liste EXACTE des k NodeId rendus par l'index ordonne par valeur. Le
        // reste du plan (projection + SortOperator.with_limit(k)) est INCHANGE,
        // donc le resultat est identique au tri complet, mais ne lit que ~k slots.
        // Uniquement pour un scan NU (sans input propre).
        if scan.input.is_none()
            && let Some((var, ids)) = self.restriction_scan.borrow().as_ref()
            && var == &scan.variable
        {
            let op: Box<dyn Operator> = Box::new(
                obrain_core::execution::operators::NodeListOperator::new(ids.clone(), 2048),
            );
            return Ok((op, vec![scan.variable.clone()]));
        }
        let mut scan_op = if let Some(label) = &scan.label {
            ScanOperator::with_label(Arc::clone(&self.store) as Arc<dyn GraphStore>, label)
        } else {
            ScanOperator::new(Arc::clone(&self.store) as Arc<dyn GraphStore>)
        };
        // (LIMIT-croissant) Plafond posé par `plan_limit` pour ce scan NU.
        if scan.input.is_none()
            && let Some((var, cap)) = self.limit_scan_cap.borrow().as_ref()
            && var == &scan.variable
        {
            scan_op = scan_op.with_max_rows(*cap);
        }

        // Apply MVCC context if available
        let scan_operator: Box<dyn Operator> =
            Box::new(scan_op.with_transaction_context(self.viewing_epoch, self.transaction_id));

        // If there's an input, chain operators with a nested loop join (cross join)
        if let Some(input) = &scan.input {
            let (input_op, mut input_columns) = self.plan_operator(input)?;

            // If the scan variable already exists in the input (e.g., from a
            // correlated ParameterScan), skip the redundant scan and reuse the
            // bound value. This avoids a cross product in CALL { WITH var MATCH (var)... }.
            if input_columns.contains(&scan.variable) {
                return Ok((input_op, input_columns));
            }

            // Build output schema: input columns + scan column
            let mut output_schema: Vec<LogicalType> =
                input_columns.iter().map(|_| LogicalType::Any).collect();
            output_schema.push(LogicalType::Node);

            // Add scan column to input columns
            input_columns.push(scan.variable.clone());

            // Une jointure évalue sa droite (le balayage) avant de tirer sa gauche (la
            // clause précédente) : si cette clause écrit ce que le balayage lit, elle va
            // d'abord au bout, et le balayage attend (#522).
            let (input_op, scan_operator): (Box<dyn Operator>, Box<dyn Operator>) =
                if super::barriere::scan_en_conflit(scan) {
                    let (eager, prise) =
                        obrain_core::execution::operators::EagerOperator::new(input_op, None);
                    (
                        Box::new(eager),
                        Box::new(obrain_core::execution::operators::PrealableOperator::new(
                            scan_operator,
                            prise,
                        )),
                    )
                } else {
                    (input_op, scan_operator)
                };

            // Use nested loop join to combine input rows with scanned nodes
            let join_op = Box::new(NestedLoopJoinOperator::new(
                input_op,
                scan_operator,
                None, // No join condition (cross join)
                PhysicalJoinType::Cross,
                output_schema,
            ));

            Ok((join_op, input_columns))
        } else {
            let columns = vec![scan.variable.clone()];
            Ok((scan_operator, columns))
        }
    }
}
