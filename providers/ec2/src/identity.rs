//! Verifies EC2 instance identity documents fetched by `ec2-boot` ([`Identity`]): signed by the
//! region's AWS key, matching the launched instance/account/region and the peer IP, admitted once.
//!
//! It is the check of SPIRE's `aws_iid` node attestor, which trusts an instance on its first use,
//! and of Vault's `ec2` login, where `disallow_reauthentication` holds an instance to one login
//! and `token_bound_cidrs` binds it to the peer's address:
//! <https://github.com/spiffe/spire/blob/a676d95d6e6992ce73715f01c17525e60b50b5e8/pkg/server/plugin/nodeattestor/awsiid/iid.go#L330-L353>,
//! <https://github.com/hashicorp/vault/blob/558abfa75702b5dab4c98e86b802fb9aef43b0eb/builtin/credential/aws/path_login.go#L477-L513>,
//! <https://github.com/hashicorp/vault/blob/558abfa75702b5dab4c98e86b802fb9aef43b0eb/builtin/credential/aws/path_login.go#L771-L779>.
//!
//! What it leaves open is what SPIRE says of `aws_iid`: whatever runs on the instance before
//! `sandboxd` presents its document could present it first. Only the image's root services and the
//! boot run there before it, and the container never reaches the metadata:
//! <https://github.com/spiffe/spire/blob/a676d95d6e6992ce73715f01c17525e60b50b5e8/doc/plugin_server_nodeattestor_aws_iid.md#L86-L91>.
//!
//! The key is the one in AWS's certificate for the region (`IDENTITY_CERTIFICATES`, which
//! `cargo xtask aws-certificates` writes from AWS's page), whose dates go unchecked, as SPIRE
//! checks none of its certificate's and AWS's own steps take the key alone out of it:
//! <https://github.com/spiffe/spire/blob/a676d95d6e6992ce73715f01c17525e60b50b5e8/pkg/server/plugin/nodeattestor/awsiid/awsca.go#L10-L42>,
//! <https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/verify-iid.html>.

use std::fmt;
use std::net::IpAddr;
use std::rc::Rc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
#[cfg(all(target_os = "linux", feature = "live"))]
pub(crate) use certificates::IDENTITY_CERTIFICATES;
use ec2_boot::Identity;
use provider::Admits;
use schema::sandbox::Attestation;
use serde::Deserialize;

#[cfg(all(target_os = "linux", feature = "live"))]
#[path = "identity/certificates.rs"]
mod certificates;
#[cfg(all(target_os = "linux", feature = "live"))]
#[path = "identity/rsa.rs"]
mod rsa;

type Verify = dyn Fn(&[u8], &[u8]) -> bool;

/// The identity documents of an envelope's instances: those that its region's key signs, which
/// name its account and region.
#[derive(Clone)]
pub(crate) struct Documents {
    verify: Rc<Verify>,
    account: String,
    region: String,
}

impl fmt::Debug for Documents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Documents")
            .field("account", &self.account)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

/// What [`Documents::is_of`] reads of a document; AWS's documents hold more.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
    account_id: String,
    region: String,
    instance_id: String,
    private_ip: IpAddr,
}

impl Documents {
    pub(super) fn new(
        region: String,
        account: String,
        verify: impl Fn(&[u8], &[u8]) -> bool + 'static,
    ) -> Self {
        Self {
            region,
            account,
            verify: Rc::new(verify),
        }
    }

    pub(crate) fn admits(self, instance_id: String) -> Admits {
        Box::new(move |attestation: &Attestation, peer: IpAddr| {
            self.is_of(attestation, &instance_id, peer)
        })
    }

    fn is_of(
        &self,
        attestation: &Attestation,
        instance_id: &str,
        peer: IpAddr,
    ) -> Result<(), String> {
        let region = &self.region;
        let Ok(Identity {
            document,
            signature,
        }) = serde_json::from_slice(attestation.bytes())
        else {
            return Err(
                "the attestation isn't an EC2 instance's identity document and its \
                        signature, as JSON: expected them as `ec2-boot` reads them"
                    .to_owned(),
            );
        };
        // Base64 in lines, as the instance's metadata serves it.
        let signature: String = signature.split_ascii_whitespace().collect();
        let signature = (STANDARD.decode(signature))
            .map_err(|error| format!("the document's signature isn't base64: {error}"))?;
        // The signature is checked first, so that nothing else of the document is read unless
        // AWS signed it. A key that AWS changes fails this check for each sandbox of its region
        // until `IDENTITY_CERTIFICATES` holds the new certificate.
        if !(self.verify)(document.as_bytes(), &signature) {
            return Err(format!(
                "the identity document's signature doesn't verify with the key of AWS's \
                 certificate for {region}: expected a document that AWS signed, of an instance \
                 there, by the key of the certificate that the provider holds"
            ));
        }
        let document = serde_json::from_str::<Document>(&document).map_err(|error| {
            format!(
                "the signed identity document can't be read: {error}: expected its \
                 `accountId`, `region`, `instanceId` and `privateIp`"
            )
        })?;
        // Several regions share a key, so the account and the instance pin the sandbox.
        if document.account_id != self.account {
            return Err(
                "the identity document names an account other than the envelope's: \
                        expected an instance of the envelope's account"
                    .to_owned(),
            );
        }
        if document.region != self.region {
            return Err(format!(
                "the identity document names region `{}`: expected {region}, the envelope's",
                document.region
            ));
        }
        if document.instance_id != instance_id {
            return Err(
                "the identity document names an instance that no start awaits: \
                        expected that of an instance launched for a sandbox"
                    .to_owned(),
            );
        }
        // The address binding rests on EC2's source and destination check, which drops a packet
        // whose source address isn't its sender's.
        if document.private_ip != peer {
            return Err(format!(
                "the connection comes from {peer}, not {}, the private address that its identity \
                 document names: expected it from its instance's own address, with no network \
                 address translation between",
                document.private_ip
            ));
        }
        Ok(())
    }
}
