const assert = require("node:assert/strict");
const { createHash, createPublicKey, verify } = require("node:crypto");
const { test } = require("node:test");
const { signed_examples: jwt, samples, cases } = require("./conformance.json");

const sample = (schema, index = 0) => samples.filter(row => row.schema === schema)[index].value;
const hash = value => createHash("sha256").update(value).digest("base64url");

function check(token, key, header, claims) {
  const [encodedHeader, encodedClaims, signature] = token.split(".");
  const decode = value => JSON.parse(Buffer.from(value, "base64url"));
  assert.deepEqual(decode(encodedHeader), header);
  assert.deepEqual(decode(encodedClaims), claims);
  assert(verify("sha256", Buffer.from(encodedHeader + "." + encodedClaims), {
    key: createPublicKey({ key: jwt.public_keys[key], format: "jwk" }),
    dsaEncoding: "ieee-p1363",
  }, Buffer.from(signature, "base64url")));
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
  assert.equal(intent.profile_id, create.profile_id);
  assert.deepEqual(intent.operations, create.binding.operations);
  assert.equal(intent.client_key_thumbprint, create.binding.client_key_thumbprint);
  const deletion = cases.lease_expiry[5].request.value;
  const { key_id, exp, operation_id, ...target } = sample("DeleteAuthorizationClaims");
  assert.deepEqual(target, deletion.target);
  assert.equal(deletion.operation_id, operation_id);
  assert.equal(deletion.originating_key_id, key_id);
  assert(exp > 0);
});
