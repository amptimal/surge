# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
"""Separate an evaluator rejection of an export from solver termination."""


def label(v):
    e = v.get("evaluation") or {}
    if not v:
        return "evaluation missing"
    if (v.get("solution") or {}).get("pass") != 1:
        return "export invalid"
    if e.get("feas") == 1:
        if e.get("phys_feas") != 1:
            return "physical check"
        return "score missing"
    keys = list((e.get("infeas_diagnostics") or {}).keys())
    if keys and all(k.startswith("viol_sd_t_p_ramp_") for k in keys):
        return "ramp fail"
    if keys and any(
        k.startswith(
            ("viol_sd_t_p_rr", "viol_sd_t_p_nsc", "viol_sd_t_p_scr", "viol_sd_t_p_rg")
        )
        for k in keys
    ):
        return "reserve fail"
    return "export rejected"


def reason(v):
    e = v.get("evaluation") or {}
    if (
        (v.get("solution") or {}).get("pass") == 1
        and e.get("feas") == 1
        and e.get("phys_feas") == 0
    ):
        violations = []
        for axis, unit in [("p", "active"), ("q", "reactive")]:
            for suffix in ("max", "min"):
                item = e.get(f"viol_bus_t_{axis}_balance_{suffix}") or {}
                if isinstance(item.get("val"), (float, int)):
                    violations.append((abs(item["val"]), unit, item.get("idx") or {}))
        note = "The evaluator scored this export with a power balance penalty."
        if violations:
            magnitude, unit, idx = max(violations, key=lambda x: x[0])
            interval = (
                f", interval {idx['1'] + 1}" if isinstance(idx.get("1"), int) else ""
            )
            note += f" Largest {unit} power mismatch at {idx.get('0', 'unknown bus')}{interval} was {magnitude:.6g} p.u."
        return note
    parts = []
    for k, d in (e.get("infeas_diagnostics") or {}).items():
        idx = d.get("idx") or {}
        loc = str(idx.get("0", ""))
        if isinstance(idx.get("1"), int):
            loc += f" · interval {idx['1'] + 1}"
        what = {
            "viol_sd_t_p_ramp_dn_max": "ramp down",
            "viol_sd_t_p_ramp_up_max": "ramp up",
            "viol_sd_t_p_rru_on_max": "online up reserve",
            "viol_sd_t_p_rru_off_max": "offline up reserve",
            "viol_sd_t_p_nsc_max": "non-spinning reserve",
            "viol_pr_t_p_off_max": "offline producer capacity",
        }.get(k, k)
        parts.append(
            f"{loc} · {what} excess {d['val']:.7g} pu"
            if isinstance(d.get("val"), (int, float))
            else what
        )
    return (
        "The evaluator rejected the exported schedule. " + ". ".join(parts) + "."
        if parts
        else "The export failed validation. See the evaluator report for details."
    )
