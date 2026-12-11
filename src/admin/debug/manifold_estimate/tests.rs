use tuwunel_service::migrations::manifold::{
	estimate::Estimate,
	sink::{Count, Total},
};

use super::render;

#[test]
fn render_prints_exact_rows_and_bytes() {
	let total = |rows, bytes| Total { rows, bytes };
	let rows = Count {
		main: total(5, 1000),
		side: total(1, 50),
		index: total(3, 30),
		meta: total(4, 40),
		tail: total(1, 9),
		current: total(7, 253),
	};

	let estimate = Estimate { rows, ..Estimate::default() };

	let rendered = render(&estimate).expect("an estimate renders");
	let rows = [
		"| main | 5 | 1000 (",
		"| side | 1 | 50 (",
		"| index | 3 | 30 (",
		"| meta | 5 | 49 (",
		"| current state | 7 | 253 (",
		"| total | 21 | 1382 (",
	];

	for row in rows {
		assert!(rendered.contains(row), "the report holds `{row}`:\n{rendered}");
	}
}
