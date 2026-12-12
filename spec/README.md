# The gate's spec, pinned

`SPEC.md` and `conformance/` are a copy of [stilebase/sdk](https://github.com/stilebase/sdk) at `b7aa61f` (its main,
SDKs 0.3.2). **Change them there, then copy them here**: every Stilebase gate follows the same spec and passes the
same cases. This gate is a proxy, so section 12 and `proxy_answers` apply to it too.

## Taking a new version

In a pull request, after the change is merged in stilebase/sdk: copy its `SPEC.md` and `conformance/` here (nothing
else), update the commit above, and make the gate pass the new cases in the same pull request.
