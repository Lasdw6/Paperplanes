const assert = require("node:assert/strict");
const { createHash, createPublicKey, verify } = require("node:crypto");
const { test } = require("node:test");
const { signed_examples: jwt, samples, cases, access_cases: accessCases } = require("./conformance.json");

const sample = (schema, index = 0) => samples.filter(row => row.schema === schema)[index].value;
const hash = value => createHash("sha256").update(value).digest("base64url");

function verifyEnvelope(token, trustedKeys, typ) {
  const parts = token.split(".");
  assert.equal(parts.length, 3);
  const [encodedHeader, encodedClaims, signature] = parts;
  const decode = value => JSON.parse(Buffer.from(value, "base64url"));
  const header = decode(encodedHeader);
  assert.equal(header.alg, "ES256");
  assert.equal(header.typ, typ);
  assert.ok(Object.hasOwn(trustedKeys, header.kid ?? "proof"));
  const publicKey = createPublicKey({ key: trustedKeys[header.kid ?? "proof"], format: "jwk" });
  assert.equal(publicKey.asymmetricKeyDetails.namedCurve, "prime256v1");
  assert.equal(Buffer.from(signature, "base64url").length, 64);
  assert(verify("sha256", Buffer.from(encodedHeader + "." + encodedClaims), {
    key: publicKey,
    dsaEncoding: "ieee-p1363",
  }, Buffer.from(signature, "base64url")));
  return { header, claims: decode(encodedClaims) };
}

function check(token, key, header, claims) {
  const trustedKeys = { [header.kid ?? "proof"]: jwt.public_keys[key] };
  assert.deepEqual(verifyEnvelope(token, trustedKeys, header.typ), { header, claims });
}

test("bootstrap and local renewal bind the same sandbox and key", () => {
  const bootstrap = sample("TokenClaims");
  const session = sample("TokenClaims", 1);
  const proofHeader = sample("DpopHeader");
  const execProof = sample("DpopClaims");
  const renewalProof = sample("DpopClaims", 1);
  const grant = sample("ContinuationGrant");
  const [challenge, credential] = cases.local_renewal_and_revocation;
  check(jwt.bootstrap, "signer-1", sample("BootstrapHeader"), bootstrap);
  check(jwt.local_session, "runtime-session-1", sample("SessionHeader"), session);
  check(jwt.exec_proof, "client", proofHeader, execProof);
  check(jwt.renewal_proof, "client", proofHeader, renewalProof);
  assert.equal(execProof.ath, hash(jwt.bootstrap));
  assert.equal(renewalProof.nonce, challenge.response.value.nonce);
  assert.equal(renewalProof.ath, undefined);
  assert.equal(credential.response.value.access_token, jwt.local_session);
  const { crv, kty, x, y } = proofHeader.jwk;
  const thumbprint = hash(JSON.stringify({ crv, kty, x, y }));
  for (const claims of [bootstrap, session]) {
    assert.deepEqual(claims.cnf, { jkt: thumbprint });
    assert.equal(claims.sub, grant.target.sandbox_id);
    assert.equal(claims.generation, grant.target.generation);
    assert.equal(claims.grant_id, grant.grant_id);
    assert.deepEqual(claims.operations, grant.operations);
    assert(claims.exp <= Math.min(claims.iat + 300, Date.parse(grant.lease_expires_at) / 1000));
  }
});

test("customer intent, signer set and delete authorization use separate trust", () => {
  for (const [token, kid, typ, schema] of [
    [jwt.customer_intent, "customer-1", "pp-customer-intent+jwt", "CustomerIntentClaims"],
    [jwt.signer_set, "root-1", "pp-signers+jwt", "SignerSetClaims"],
    [jwt.delete_authorization, "delete-1", "pp-customer-delete+jwt", "DeleteAuthorizationClaims"],
  ]) {
    check(token, kid, { alg: "ES256", typ, kid }, sample(schema));
  }
  const create = cases.customer_signed_binding[0].request.value;
  assert.equal(create.binding.customer_intent, jwt.customer_intent);
  const intent = sample("CustomerIntentClaims");
  assert.equal(intent.account_id, create.attempt.account_id);
  assert.equal(intent.host_id, create.attempt.host_id);
  assert.equal(intent.profile_id, create.profile_id);
  assert.equal(intent.profile_revision, create.profile_revision);
  assert.deepEqual(intent.metadata, create.metadata);
  assert.equal(intent.timeout_seconds, create.timeout_seconds);
  assert.deepEqual(intent.operations, create.binding.operations);
  assert.equal(intent.client_key_thumbprint, create.binding.client_key_thumbprint);
  assert.equal(Buffer.from(intent.create_nonce, "base64url").length, 16);
  assert(intent.exp > intent.iat && intent.exp - intent.iat <= 300);

  const deleteHeader = { alg: "ES256", typ: "pp-customer-delete+jwt", kid: "delete-1" };
  for (const [index, token] of [jwt.delete_authorization, jwt.protected_delete_authorization].entries()) {
    const claims = sample("DeleteAuthorizationClaims", index);
    check(token, "delete-1", deleteHeader, claims);
    const deletion = cases.lease_expiry[index === 0 ? 5 : 7].request.value;
    const { iss, aud, iat, exp, key_id, originating_key_id, jti, operation_id, ...target } = claims;
    assert.match(jti, /^[a-f0-9-]{36}$/);
    assert.equal(iss, "https://paperplanes.sh");
    assert.equal(aud, "paperplanes.pilot.customer-delete.v1");
    assert.deepEqual(target, deletion.target);
    assert.equal(deletion.operation_id, operation_id);
    assert.equal(deletion.originating_key_id, originating_key_id);
    assert.equal(key_id, index === 0 ? "key-1" : "key-2");
    assert(exp > iat && exp - iat <= 60);
  }
});

test("signed bootstrap requires the account's purpose-specific ES256 trust", () => {
  const { typ, kid } = sample("BootstrapHeader");
  const trust = { [kid]: jwt.public_keys[kid] };
  const wrongAccountTrust = { [kid]: jwt.public_keys["root-1"] };
  assert.throws(() => verifyEnvelope(jwt.bootstrap, wrongAccountTrust, typ));
  assert.throws(() => verifyEnvelope(jwt.bootstrap, {}, typ));
  assert.throws(() => verifyEnvelope(jwt.bootstrap, trust, sample("SessionHeader").typ));
  const [, payload, signature] = jwt.bootstrap.split(".");
  const header = Buffer.from(JSON.stringify({ alg: "HS256", typ, kid })).toString("base64url");
  assert.throws(() => verifyEnvelope([header, payload, signature].join("."), trust, typ), /ES256/);
});

// These assertions check draft access rules against signed examples before a
// runtime verifier exists. The request carries the local authorization context.
function accessCode(request) {
  const { typ, kid } = sample("BootstrapHeader");
  const token = verifyEnvelope(jwt.bootstrap, { [kid]: jwt.public_keys[kid] }, typ).claims;
  const proof = verifyEnvelope(jwt.exec_proof, { proof: jwt.public_keys.client }, "dpop+jwt");
  const grant = sample("ContinuationGrant");
  const { target, now } = request;
  if (token.iss !== "https://paperplanes.sh" || token.aud !== "paperplanes.runtime.data.v1"
      || token.account_id !== target.account_id || token.host_id !== target.host_id
      || token.sub !== target.sandbox_id || token.generation !== target.generation
      || token.grant_id !== grant.grant_id || token.iat > token.nbf || token.nbf >= token.exp
      || now + 30 < token.nbf || now >= token.exp || token.exp - token.iat > 300) {
    return "invalid_token";
  }
  const { crv, kty, x, y } = proof.header.jwk;
  const thumbprint = hash(JSON.stringify({ crv, kty, x, y }));
  if (proof.claims.htm !== request.htm || proof.claims.htu !== request.htu
      || proof.claims.ath !== hash(jwt.bootstrap) || proof.claims.iat < now - 60
      || proof.claims.iat > now + 30 || request.proof_seen
      || token.cnf.jkt !== thumbprint || grant.client_key_thumbprint !== thumbprint) {
    return "invalid_dpop_proof";
  }
  if (request.nonce && proof.claims.nonce !== request.nonce) return "use_dpop_nonce";
  if (request.revoked) return "grant_revoked";
  if (!token.operations.includes(request.operation) || !grant.operations.includes(request.operation)) {
    return "insufficient_scope";
  }
  return null;
}

for (const { name, request, code } of accessCases) {
  test(`direct auth fixture: ${name}`, () => assert.equal(accessCode(request), code));
}
