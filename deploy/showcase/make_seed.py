#!/usr/bin/env python3
"""Regenerate seed.json for the showcase container (stdlib only, deterministic).

Sources, nothing invented:
  * references: the fictional bond + issuer/calendar/convention/identifier
    command in crates/convex-ext-file/tests/fixtures/instrument-master.json
  * curves: version-1 curve recipes from tools/core_snapshot_workflow.prepare()
    (synthetic, quality "Demo"), and two flat EUR curves of the showcase's own, equally
    synthetic: the ESTR projection P.ESTR, and D.EURUSD, which discounts EUR cash under USD
    collateral
  * pricing_configs: one USD configuration naming those curves' roles
    (discount D.OIS, swap benchmark P.SOFR), recorded with the curves, and the dated
    swap a yield-yield asset swap spread is taken against: an annual SOFR OIS on the
    fixture calendar, whose index P.SOFR projects. Its cross-currency basis swap brings that
    spread into EUR: quarterly ESTR against SOFR under USD collateral, the USD leg resetting
  * the two swaps' records: fictional USD SOFR and EUR ESTR rate indices, compounded with no
    lookback so each period prices on two curve points, and the two conventions
  * market data keys: one curve-value observable for each of those curves' nodes,
    and its binding to the curves' synthetic source. A discount factor or survival
    probability of 1 at time 0 is the curve's definitional origin, not market data.

It also writes boot.template.json: what the live showcase records at each boot,
with @NOW@ replaced by the boot time. That is one book holding the seeded bond, and
version-2 revisions of the four curves the configuration names. They are the same synthetic
recipes, still quality "Demo", recorded at boot so they are fresh for the live runtime.
Usage: python deploy/showcase/make_seed.py
"""
import json
import math
import sys
from datetime import datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'tools'))
import core_snapshot_workflow as core  # noqa: E402
import fixtures  # noqa: E402

# prepare() reads xz-packed library fixtures; a clean checkout has only the archives.
fixtures.materialize()
capture, _plan, _factors = core.prepare()
master = json.loads((ROOT / 'crates/convex-ext-file/tests/fixtures/instrument-master.json').read_text())
curves = [c for c in capture['curves'] if c['version'] == 1]
recorded_at = curves[0]['recorded_at']


def eur_curve(curve_id, role, representation, interpolation, unit, values):
    """A synthetic EUR curve of the showcase's own, recorded with the others: `values` at
    years 0 and 50."""
    projection = next(c for c in curves if c['curve_id'] == 'P.SOFR')
    curve = json.loads(json.dumps(projection))
    curve.update(curve_id=curve_id, source='showcase.synthetic.curves')
    curve['recipe'].update(
        key=dict(id=curve_id, version='1'), role=role, currency='EUR',
        representation=representation, interpolation=interpolation,
        source=dict(Nodes=[dict(pillar=dict(Tenor=years), quote=dict(value=value, unit=unit))
                           for years, value in zip((0, 50), values)]))
    return curve


# Continuous zero rates. P.SOFR is 50 bp over the USD discount curve, so EUR cash discounted 65 bp
# under ESTR puts the basis on the ESTR leg near -15 bp.
ESTR_RATE, EUR_UNDER_USD_RATE = 0.020, 0.0135
curves += [
    eur_curve('P.ESTR', dict(kind='Projection', index_id='EUR.ESTR'),
              dict(ZeroRates=dict(compounding='Continuous')), 'Linear', 'DecimalRate',
              (ESTR_RATE, ESTR_RATE)),
    eur_curve('D.EURUSD', dict(kind='Discount', collateral_currency='USD'),
              'DiscountFactors', 'LogLinear', 'DiscountFactor',
              (1.0, math.exp(-50 * EUR_UNDER_USD_RATE))),
]
recorded_ms = int(datetime.fromisoformat(recorded_at.replace('Z', '+00:00')).timestamp() * 1000)
roles = {c['curve_id']: c['recipe']['role']['kind'] for c in curves}
roles_index = {c['curve_id']: c['recipe']['role'].get('index_id') for c in curves}
assert roles['D.OIS'] == 'Discount' and roles['P.SOFR'] == 'Projection', roles
pricing = dict(
    config_id='SHOWCASE-USD',
    description='Showcase: USD bonds use the demo D.OIS discount and P.SOFR swap curves',
    applies_to=dict(currency='USD'),
    # Configuration validation admits only a mid market-quote model.
    pricing_spec=dict(MarketQuote=dict(side='Mid')),
    bid_ask_spread=None,
    analytics_curves=dict(
        discount_curve='D.OIS', government_curve=None, swap_curve='P.SOFR', frn_reference_curve=None
    ),
    priority=None,
    active=True,
    version=1,
    created_at=recorded_ms,
    updated_at=recorded_ms,
    dated_swap=dict(
        convention_id='usd-sofr-ois',
        collateral_agreement=dict(id='usd-csa', version=1),
        term_resets=None,
    ),
    cross_currency_basis=dict(
        convention_id='eurusd-estr-sofr',
        collateral_agreement=dict(id='usd-csa', version=1),
        bond_discount_curve='D.OIS',
        funding_discount_curve='D.EURUSD',
        funding_projection_curve='P.ESTR',
    ),
)
# The curves the configuration names, which a Live runtime needs fresh.
CONFIGURED_CURVES = ('D.OIS', 'P.SOFR', 'P.ESTR', 'D.EURUSD')
# A node's quote unit, as the key's unit; a discount factor or survival probability is
# also the curve value's measure.
UNITS = {'DiscountFactor': 'discount_factor', 'SurvivalProbability': 'survival_probability',
         'DecimalRate': 'decimal_rate', 'PercentRate': 'percent_rate'}
MEASURED = ('DiscountFactor', 'SurvivalProbability')


def curve_value_keys(curve):
    """The observable and binding of each of `curve`'s supplied nodes."""
    recipe = curve['recipe']
    changes = []
    for node in recipe['source']['Nodes']:
        unit = node['quote']['unit']
        years = str(node['pillar']['Tenor'])
        if unit in MEASURED and float(years) == 0 and node['quote']['value'] == 1:
            continue  # the definitional origin
        if unit in MEASURED:
            measure = UNITS[unit]
        else:
            measure = 'zero_spread' if recipe['role']['kind'] == 'IssuerSpread' else 'zero_rate'
        rendered = years[:-2] if years.endswith('.0') else years
        key = f"curve_value:{curve['curve_id']}/{measure}:t{rendered}"
        effective = {'from': curve['recorded_at'], 'until': None}
        provenance = dict(source=curve['source'], evidence_reference=f"showcase:{key}")
        changes.append(dict(expected_version=None, definition=dict(kind='observable', definition=dict(
            market_data_key=key,
            kind=dict(kind='curve_value', curve_id=curve['curve_id'], measure=measure),
            schedule=dict(kind='model_time', years=years),
            unit=UNITS[unit], sides='mid', effective=effective, provenance=provenance))))
        changes.append(dict(expected_version=None, definition=dict(kind='source_binding', definition=dict(
            market_data_key=key, source=curve['source'],
            external=dict(kind='provider', namespace=curve['source'], value=key),
            fields=dict(mid='value'), scale='1', effective=effective, provenance=provenance))))
    return changes


calendar_id = next(change['definition']['definition']['calendar_id']
                   for change in master['command']['master_changes']
                   if change['definition']['kind'] == 'calendar')
swap_records_validity = dict(
    effective={'from': '2000-01-01T00:00:00Z', 'until': None},
    provenance=dict(source='fictional-fixture', evidence_reference='showcase:configured-swaps'))


def overnight_index(rate_index_id, index_id, currency, fixing_source, publication_hour_utc):
    return dict(kind='rate_index', definition=dict(
        rate_index_id=rate_index_id, index_id=index_id, currency=currency, kind='overnight',
        fixing_source=fixing_source, calendar=calendar_id,
        publication_lag_business_days=1, publication_utc_seconds=publication_hour_utc * 3600,
        conventions=dict(lookback_business_days=0, observation_shift=False, lockout_business_days=0),
        **swap_records_validity))


def leg(rate, frequency, **notional):
    return dict(rate=rate, frequency=frequency, day_count='Act360',
                business_day_convention='ModifiedFollowing', calendar=calendar_id,
                payment_lag_business_days=2, end_of_month=False, stub='none', **notional)


def floating(rate_index_id):
    return dict(kind='floating', rate_index=dict(id=rate_index_id, version=1))


def convention(convention_id, *legs):
    return dict(kind='convention', definition=dict(
        convention_id=convention_id, settings=dict(rates=dict(spot_lag_business_days=2, legs=list(legs))),
        **swap_records_validity))


swap_records = dict(
    idempotency_key='showcase-configured-swaps', changes=[],
    master_changes=[dict(expected_version=None, definition=definition) for definition in (
        overnight_index('usd-sofr', roles_index['P.SOFR'], 'USD', 'fictional-sofr-administrator', 13),
        overnight_index('eur-estr', roles_index['P.ESTR'], 'EUR', 'fictional-estr-administrator', 7),
        convention('usd-sofr-ois', leg(dict(kind='fixed'), 'Annual'), leg(floating('usd-sofr'), 'Annual')),
        convention('eurusd-estr-sofr', leg(floating('eur-estr'), 'Quarterly'),
                   leg(floating('usd-sofr'), 'Quarterly', notional='resets_to_fx_forward')),
    )])
market_data_keys = dict(
    idempotency_key='showcase-market-data-keys', changes=[],
    master_changes=[change for curve in curves for change in curve_value_keys(curve)])
seed = dict(
    schema_version=1,
    references=[dict(recorded_at=recorded_at, command=master['command']),
                dict(recorded_at=recorded_at, command=market_data_keys),
                dict(recorded_at=recorded_at, command=swap_records)],
    curves=curves,
    fixings=[],
    pricing_configs=[pricing],
)
out = Path(__file__).with_name('seed.json')
out.write_text(json.dumps(seed, indent=1) + '\n', newline='\n')
print(f'wrote {out} ({out.stat().st_size} bytes)')


def at_boot(curve):
    fresh = json.loads(json.dumps(curve))
    fresh['version'] = 2
    fresh['recipe']['key']['version'] = '2'
    fresh['source_time'] = fresh['recorded_at'] = '@NOW@'
    return fresh


bond_id = master['command']['changes'][0]['bond']['instrument_id']
book = dict(
    book_id='SHOWCASE-BOOK',
    owning_system='showcase-bms',
    name='Showcase book',
    currency='USD',
    description=None,
    effective={'from': '@NOW@', 'until': None},
    positions=[dict(
        instrument_id=bond_id, quantity='1000000', unit='face', reference_version=None,
        source_identifier=None, sector=None, rating=None,
    )],
    provenance=dict(source='showcase-bms', evidence_reference='showcase:boot'),
)
boot = dict(
    schema_version=1,
    references=[dict(recorded_at='@NOW@', command=dict(
        idempotency_key='showcase-book-boot',
        changes=[],
        master_changes=[dict(expected_version=None, definition=dict(kind='book', definition=book))],
    ))],
    curves=[at_boot(c) for c in curves if c['curve_id'] in CONFIGURED_CURVES],
    fixings=[],
)
out = Path(__file__).with_name('boot.template.json')
out.write_text(json.dumps(boot, indent=1) + '\n', newline='\n')
print(f'wrote {out} ({out.stat().st_size} bytes)')
