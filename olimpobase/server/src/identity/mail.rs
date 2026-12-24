//! Transactional email over SMTP.

use std::time::Duration;

use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::Mailbox,
    message::MultiPart,
    transport::smtp::{
        authentication::Credentials,
        client::{Certificate, Tls, TlsParameters},
    },
};

use super::links::{Issued, Kind};
use crate::config::{SmtpConfig, SmtpTls};

pub struct Mailer {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
}

impl Mailer {
    /// `None`, with the reason logged, when the settings are unusable.
    pub fn new(config: &SmtpConfig) -> Option<Self> {
        Self::build(config).map_err(|err| tracing::error!(%err, "invalid SMTP settings; email is disabled")).ok()
    }

    fn build(config: &SmtpConfig) -> Result<Self, Box<dyn std::error::Error>> {
        let mut builder = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&config.host)
            .port(config.port)
            .timeout(Some(Duration::from_secs(10)));
        let implicit = config.tls == SmtpTls::Implicit || (config.tls == SmtpTls::Auto && config.port == 465);
        if config.tls != SmtpTls::Off {
            let mut parameters = TlsParameters::builder(config.host.clone());
            if let Some(path) = &config.ca_file {
                parameters = parameters.add_root_certificate(Certificate::from_pem(&std::fs::read(path)?)?);
            }
            let parameters = parameters.build_rustls()?;
            // `Required` fails rather than continuing in plain text.
            builder = builder.tls(if implicit { Tls::Wrapper(parameters) } else { Tls::Required(parameters) });
        }
        if let (Some(user), Some(password)) = (&config.username, &config.password) {
            builder = builder.credentials(Credentials::new(user.clone(), password.clone()));
        }
        Ok(Self { transport: builder.build(), from: config.from.parse()? })
    }

    /// Deliver in the background: the request must not wait for the relay, and
    /// waiting would also reveal whether an address has an account.
    fn send(&self, to: &str, subject: &str, text: String, html: String) {
        let to: Mailbox = match to.parse() {
            Ok(to) => to,
            Err(err) => return tracing::error!(%err, "invalid recipient address; email not sent"),
        };
        let message = Message::builder()
            .from(self.from.clone())
            .to(to)
            .subject(subject)
            .multipart(MultiPart::alternative_plain_html(text, html));
        let message = match message {
            Ok(message) => message,
            Err(err) => return tracing::error!(%err, "could not build email message"),
        };
        let transport = self.transport.clone();
        tokio::spawn(async move {
            if let Err(err) = transport.send(message).await {
                tracing::error!(%err, "could not send email");
            }
        });
    }

    /// Send the link and code for `issued` to `to`.
    pub fn send_token(&self, to: &str, issued: &Issued, link: &str) {
        let (subject, intro, action) = wording(issued.kind);
        let code = &issued.code;
        let text = format!(
            "{intro}\n\n{action}: {link}\n\nO introduce este código: {code}\n\n\
             El enlace y el código caducan en 1 hora. Si no lo pediste, ignora este correo.\n"
        );
        let html = format!(
            "<p>{intro}</p><p><a href=\"{}\">{action}</a></p><p>O introduce este código: <strong>{code}</strong></p>\
             <p>El enlace y el código caducan en 1 hora. Si no lo pediste, ignora este correo.</p>",
            escape(link)
        );
        self.send(to, subject, text, html);
    }

    /// Send only the code, for steps taken inside the application.
    pub fn send_code(&self, to: &str, issued: &Issued) {
        let (subject, intro, _) = wording(issued.kind);
        let code = &issued.code;
        self.send(
            to,
            subject,
            format!("{intro}\n\nTu código: {code}\n\nCaduca en 1 hora. Si no lo pediste, ignora este correo.\n"),
            format!("<p>{intro}</p><p>Tu código: <strong>{code}</strong></p><p>Caduca en 1 hora.</p>"),
        );
    }

    /// Tell the current address that a change was requested.
    pub fn send_email_change_notice(&self, to: &str) {
        let body = "Se ha pedido cambiar el correo de tu cuenta. Si no fuiste tú, cambia tu contraseña y \
                    cierra las sesiones abiertas.";
        self.send(to, "Cambio de correo solicitado", body.to_owned(), format!("<p>{body}</p>"));
    }
}

fn wording(kind: Kind) -> (&'static str, &'static str, &'static str) {
    match kind {
        Kind::Confirmation => ("Confirma tu correo", "Confirma tu dirección para activar la cuenta.", "Confirmar"),
        Kind::Magiclink => ("Tu enlace de acceso", "Usa este enlace para iniciar sesión.", "Iniciar sesión"),
        Kind::Recovery => ("Restablece tu contraseña", "Has pedido restablecer la contraseña.", "Restablecer"),
        Kind::Invite => ("Te han invitado", "Has recibido una invitación para crear tu cuenta.", "Aceptar invitación"),
        Kind::EmailChange => ("Confirma tu nuevo correo", "Confirma que esta es tu nueva dirección.", "Confirmar"),
        Kind::EmailChangeCurrent => (
            "Autoriza el cambio de correo",
            "Se ha pedido cambiar el correo de tu cuenta. Confirma solo si fuiste tú.",
            "Autorizar",
        ),
        // Sent without a link, by `send_code`.
        // Phone kinds are never mailed.
        Kind::Reauthentication | Kind::Sms | Kind::PhoneChange => {
            ("Tu código de verificación", "Confirma que eres tú.", "Verificar")
        }
    }
}

fn escape(value: &str) -> String {
    value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_html() {
        assert_eq!(escape("a\"><script>&"), "a&quot;&gt;&lt;script&gt;&amp;");
    }
}
