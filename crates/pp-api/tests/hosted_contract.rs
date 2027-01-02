use pp_api::hosted::*;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

fn roundtrip<T: Serialize + DeserializeOwned>(value: &Value) -> Value {
    serde_json::to_value(serde_json::from_value::<T>(value.clone()).unwrap()).unwrap()
}

#[test]
fn hosted_contract_fixtures_roundtrip() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../contracts/runtime-api/hosted-v1/conformance.json"
    ))
    .unwrap();
    let steps = fixture["cases"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|steps| {
            steps
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|step| [&step["request"], &step["response"]])
        });
    for sample in steps
        .chain(fixture["samples"].as_array().unwrap())
        .filter(|sample| !sample.is_null())
    {
        let value = &sample["value"];
        let decoded = match sample["schema"].as_str().unwrap() {
            "BootstrapHeader" => roundtrip::<BootstrapHeader>(value),
            "ContinuationGrant" => roundtrip::<ContinuationGrant>(value),
            "Create" => roundtrip::<Create>(value),
            "CreateOutcome" => roundtrip::<CreateOutcome>(value),
            "CreateStatus" => roundtrip::<CreateStatus>(value),
            "Credential" => roundtrip::<Credential>(value),
            "CustomerIntentClaims" => roundtrip::<CustomerIntentClaims>(value),
            "DataError" => roundtrip::<DataError>(value),
            "Delete" => roundtrip::<Delete>(value),
            "DeleteAuthorizationClaims" => roundtrip::<DeleteAuthorizationClaims>(value),
            "DeleteOutcome" => roundtrip::<DeleteOutcome>(value),
            "DpopClaims" => roundtrip::<DpopClaims>(value),
            "DpopHeader" => roundtrip::<DpopHeader>(value),
            "DrainState" => roundtrip::<DrainState>(value),
            "Get" => roundtrip::<Get>(value),
            "InstallSignerSet" => roundtrip::<InstallSignerSet>(value),
            "InventoryPage" => roundtrip::<InventoryPage>(value),
            "LeasePolicy" => roundtrip::<LeasePolicy>(value),
            "List" => roundtrip::<List>(value),
            "Patch" => roundtrip::<Patch>(value),
            "PatchOutcome" => roundtrip::<PatchOutcome>(value),
            "RevocationApplied" => roundtrip::<RevocationApplied>(value),
            "RevokeAccess" => roundtrip::<RevokeAccess>(value),
            "Sandbox" => roundtrip::<Sandbox>(value),
            "SessionChallenge" => roundtrip::<SessionChallenge>(value),
            "SessionChallengeRequest" => roundtrip::<SessionChallengeRequest>(value),
            "SessionHeader" => roundtrip::<SessionHeader>(value),
            "SessionRequest" => roundtrip::<SessionRequest>(value),
            "SetDrain" => roundtrip::<SetDrain>(value),
            "SignerSetApplied" => roundtrip::<SignerSetApplied>(value),
            "SignerSetClaims" => roundtrip::<SignerSetClaims>(value),
            "TokenClaims" => roundtrip::<TokenClaims>(value),
            "AdmissionCapacity" => roundtrip::<AdmissionCapacity>(value),
            "HostedCapacity" => roundtrip::<pp_api::power::HostedCapacity>(value),
            "UsageEvent" => roundtrip::<UsageEvent>(value),
            name => panic!("unknown fixture schema {name}"),
        };
        assert_eq!(&decoded, value, "{}", sample["schema"]);
    }
}
