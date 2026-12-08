# Paperplanes v0.1.0-alpha.13 partial reliability evidence

The release gate is pending. The KVM metal preflight required SSH to return after reboot with the XFS sandbox and ext4 state mounts present and the runtime services healthy. Three tagged EC2 metal hosts reported system reachability impairment before that check completed. Runtime and Pilot were installed on the second and third hosts. Pilot connection, density, request SLIs, soak duration, fault results, and the final sandbox resource checkpoint remain unmeasured. The release report generator requires a soak report, so the paired reports and PRs are pending.

The separate hosted fixture ran the verified runtime with nested KVM and a 60-second lease maximum. All 10 lease trials succeeded. The inventory was empty before and after the probe. The raw results and observed versions and hashes are included here.

GitHub staged the attested draft from c710f8f76a42649c23c41ea6a54887093686ef70. The draft remained staged on the final GitHub check. [Release workflow](https://github.com/Lasdw6/Paperplanes/actions/runs/47742263744).
