//! Requests executed on curves built beforehand, against the same requests holding their recipes.
#[path = "../../../tests/fixtures/packed.rs"]
mod packed;
use convex::curve_contracts::{build_curve_set, CurveSet};
use convex::library::*;
use serde_json::Value;

/// The bond and optional bond requests of `corpus` that hold curves, by case ID.
fn bond_requests(corpus: &str) -> Vec<(String, LibraryRequest)> {
    let corpus: Value = serde_json::from_str(packed::text(corpus)).unwrap();
    let cases = corpus["cases"].as_array().unwrap().iter();
    let requests = cases.filter_map(|case| {
        let is_bond = matches!(
            case["request"]["operation"]["kind"].as_str(),
            Some("bond" | "optional_bond")
        );
        let request = || decode_request(&case["request"].to_string()).unwrap();
        is_bond.then(|| (case["id"].as_str().unwrap().to_owned(), request()))
    });
    requests
        .filter(|(_, request)| !request.inputs.curves.is_empty())
        .collect()
}

/// `request` without its recipes, and the curves they build.
fn with_curves_built(mut request: LibraryRequest) -> (LibraryRequest, CurveSet) {
    let recipes = std::mem::take(&mut request.inputs.curves);
    let built = build_curve_set(&recipes, &CurveSet::new()).unwrap();
    (request, built.curves)
}

/// Every bond operation gives the same result, or the same refusal, on curves built
/// beforehand as on their recipes, to the last digit.
#[test]
fn a_bond_is_valued_alike_on_recipes_and_on_the_curves_they_build() {
    let (mut priced, mut refused) = (0, 0);
    for corpus in ["cases", "frn-rate-risk"] {
        for (id, request) in bond_requests(&format!("tests/fixtures/library/{corpus}.json")) {
            let on_recipes = execute(&request);
            let (request, built) = with_curves_built(request);
            assert_eq!(execute_on(&request, &built), on_recipes, "{id}");
            match on_recipes {
                Ok(_) => priced += 1,
                Err(_) => refused += 1,
            }
        }
    }
    assert_eq!((priced, refused), (32, 17));
}

/// The case of `tests/fixtures/library/frn-rate-risk.json` whose projection curve is the
/// zero-basis view of its discount curve.
fn zero_basis_request() -> LibraryRequest {
    bond_requests("tests/fixtures/library/frn-rate-risk.json")
        .into_iter()
        .find(|(id, _)| id == "frn_rate_risk.overnight.zero_basis_view")
        .unwrap()
        .1
}

/// A request's own recipe may be built on a curve built beforehand, may not take its ID, and
/// reads no other version of it.
#[test]
fn a_requests_recipe_is_built_on_a_curve_built_beforehand_and_never_replaces_it() {
    let request = zero_basis_request();
    let on_recipes = execute(&request).unwrap();
    let mut over_discount = request.clone();
    let discount = over_discount.inputs.curves.remove(0);
    let built_from = |recipe| build_curve_set(&[recipe], &CurveSet::new()).unwrap().curves;
    let built = built_from(discount.clone());
    assert_eq!(execute_on(&over_discount, &built).unwrap(), on_recipes);

    // Asked to describe its curves, the request answers for its own recipes alone.
    let mut described = over_discount.clone();
    described.operation = LibraryOperation::Curves {};
    let described = execute_on(&described, &built).unwrap();
    let curves = described["data"]["curves"].as_array().unwrap();
    assert_eq!(curves.len(), 1);
    let own = &over_discount.inputs.curves[0].key.id;
    assert_eq!(curves[0]["recipe"]["key"]["id"], own.as_str());

    let replaced = execute_on(&request, &built).unwrap_err();
    assert_eq!(replaced.code, LibraryErrorCode::InvalidInput);
    assert!(
        replaced
            .message
            .contains("replacement of an immutable supplied curve"),
        "{}",
        replaced.message
    );

    let mut revised = discount;
    revised.key.version = "another-revision".into();
    let missing = execute_on(&over_discount, &built_from(revised)).unwrap_err();
    assert_eq!(missing.code, LibraryErrorCode::MissingInput);
}
