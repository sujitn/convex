//! A sequential cash fit that fails names the curve and the instrument it stopped at.
#[path = "../../convex/examples/support/cash_fixture.rs"]
mod fixture;
#[path = "support/futures.rs"]
mod futures_fixture;
use convex_analytics::cash_calibration::*;
use fixture::*;

fn fit_error(f: &Fixture, recipes: &[CashCurveRecipe]) -> CashCalibrationError {
    build(recipes, &f.resources(recipes), &f.supplied().unwrap()).unwrap_err()
}

#[test]
fn a_repo_rate_no_parameter_gives_is_named() {
    let f = Fixture::load("positive").unwrap();
    let mut recipes = f.recipes.clone();
    let repo_curve = recipes[1].curve.key.id.clone();
    let CashCalibrationHelper::Repo { input } = &mut recipes[1].helpers[1] else {
        panic!("the second curve is fitted to repo loans");
    };
    input.quote.value = 900.;
    let stopped_at = input.id.clone();
    let error = fit_error(&f, &recipes);
    let CashCalibrationError::Helper {
        curve_id,
        helper_id,
        source,
    } = &error
    else {
        panic!("{error}");
    };
    assert_eq!((curve_id, helper_id), (&repo_curve, &stopped_at));
    assert!(
        matches!(**source, CashCalibrationError::NoRoot { .. }),
        "{error}"
    );
}

#[test]
fn a_solve_that_does_not_converge_names_its_instrument() {
    let f = Fixture::load("positive").unwrap();
    let mut recipes = f.recipes.clone();
    recipes[2].bootstrap.as_mut().unwrap().max_iterations = 1;
    let error = fit_error(&f, &recipes);
    assert!(
        matches!(&error, CashCalibrationError::Helper { source, .. }
            if matches!(**source, CashCalibrationError::Root(_))),
        "{error}"
    );
}
