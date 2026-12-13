//! The key in AWS Secrets Manager (`STILEBASE_KEY_SECRET_ARN`), through AWS's own SDK: its credentials chain (an
//! instance role through IMDSv2, ECS task roles, EKS service accounts, environment variables) and its signing. TLS
//! by rustls on ring, as the rest of the gate. Neither the secret nor an error carrying it reaches a log.

use std::time::Duration;

use aws_sdk_secretsmanager::error::ProvideErrorMetadata;

/// A read of the secret, at most this long (credentials included).
const READ_LIMIT: Duration = Duration::from_secs(10);

pub struct SecretReader {
    client: aws_sdk_secretsmanager::Client,
    arn: String,
}

impl SecretReader {
    /// A reader for the secret `arn`, in `region`, with the default credentials chain.
    pub async fn new(arn: &str, region: &str) -> SecretReader {
        let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .http_client(http_client())
            .region(aws_config::Region::new(region.to_string()))
            .timeout_config(timeouts())
            .load()
            .await;
        SecretReader {
            client: aws_sdk_secretsmanager::Client::new(&config),
            arn: arn.to_string(),
        }
    }

    /// A reader against `endpoint` with fixed credentials: for tests against a fake of Secrets Manager.
    #[doc(hidden)]
    pub fn for_tests(arn: &str, endpoint: &str) -> SecretReader {
        let config = aws_sdk_secretsmanager::Config::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .http_client(http_client())
            .region(aws_config::Region::new("us-east-1"))
            .endpoint_url(endpoint)
            .credentials_provider(aws_sdk_secretsmanager::config::Credentials::new(
                "AKIDTEST", "secret", None, None, "tests",
            ))
            .timeout_config(timeouts())
            .build();
        SecretReader {
            client: aws_sdk_secretsmanager::Client::from_conf(config),
            arn: arn.to_string(),
        }
    }

    /// The secret's current value, or why there's none (never the value) and whether that says anything about the
    /// key itself (`definite`: the secret is gone, empty or not text) rather than about reaching it (unreachable,
    /// throttled, credentials, permissions), which never drops a key in use.
    pub async fn read(&self) -> Result<String, Unread> {
        let call = self.client.get_secret_value().secret_id(&self.arn).send();
        let Ok(answer) = tokio::time::timeout(READ_LIMIT, call).await else {
            return Err(Unread::passing(
                "STILEBASE_KEY_SECRET_ARN couldn't be read in time",
            ));
        };
        match answer {
            Ok(output) => output.secret_string().map(str::to_string).ok_or(Unread {
                problem: "STILEBASE_KEY_SECRET_ARN holds no text (a binary secret?)",
                definite: true,
            }),
            Err(error) => Err(match error.code() {
                Some("ResourceNotFoundException") => Unread {
                    problem: "STILEBASE_KEY_SECRET_ARN doesn't exist, or has no value yet",
                    definite: true,
                },
                Some("AccessDeniedException") | Some("UnrecognizedClientException") => {
                    Unread::passing("STILEBASE_KEY_SECRET_ARN: this gate's role may not read the secret (secretsmanager:GetSecretValue)")
                }
                Some("DecryptionFailure") => Unread::passing(
                    "STILEBASE_KEY_SECRET_ARN: this gate's role may not decrypt the secret (kms:Decrypt)",
                ),
                _ => Unread::passing("STILEBASE_KEY_SECRET_ARN couldn't be read (no credentials, or Secrets Manager unreachable)"),
            }),
        }
    }
}

/// Why the secret wasn't read (never its value).
#[derive(Clone, Copy, Debug)]
pub struct Unread {
    pub problem: &'static str,
    /// The answer is about the key (gone, empty, not text), not about reaching it.
    pub definite: bool,
}

impl Unread {
    fn passing(problem: &'static str) -> Unread {
        Unread {
            problem,
            definite: false,
        }
    }
}

fn http_client() -> aws_sdk_secretsmanager::config::SharedHttpClient {
    use aws_smithy_http_client::tls::{rustls_provider::CryptoMode, Provider};
    aws_smithy_http_client::Builder::new()
        .tls_provider(Provider::Rustls(CryptoMode::Ring))
        .build_https()
}

fn timeouts() -> aws_config::timeout::TimeoutConfig {
    aws_config::timeout::TimeoutConfig::builder()
        .connect_timeout(Duration::from_secs(3))
        .operation_timeout(READ_LIMIT)
        .build()
}
