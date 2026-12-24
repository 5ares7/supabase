//! Transactional email over SMTP.

use std::time::Duration;

use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor, message::Mailbox, message::MultiPart,
    transport::smtp::authentication::Credentials,
};

use super::links::{Issued, Kind};
use crate::config::SmtpConfig;

pub struct Mailer {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
}

impl Mailer {
    /// `None`, with the reason logged, when the settings are unusable.
    pub fn new(config: &SmtpConfig) -> Option<Self> {
        let builder = if !config.tls {
            Ok(AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&config.host))
        } else if config.port == 465 {
            AsyncSmtpTransport::<Tokio1Executor>::relay(&config.host)
        } else {
            AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&config.host)
        };
        let mut builder = builder
            .map_err(|err| tracing::error!(%err, "invalid SMTP settings; email is disabled"))
            .ok()?
            .port(config.port)
            .timeout(Some(Duration::from_secs(10)));
        if let (Some(user), Some(password)) = (&config.username, &config.password) {
            builder = builder.credentials(Credentials::new(user.clone(), password.clone()));
        }
        let from =
            config.from.parse().map_err(|err| tracing::error!(%err, "invalid OB_SMTP_FROM; email is disabled")).ok()?;
        Some(Self { transport: builder.build(), from })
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
