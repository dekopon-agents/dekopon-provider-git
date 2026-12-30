@id("prompt-reviewer")
permit(
    principal == Dekopon::Principal::"tester",
    action == Dekopon::Action::"agent.prompt",
    resource == Dekopon::Agent::"reviewer"
);

@id("reviewer-fetch")
permit(
    principal == Dekopon::Principal::"tester",
    action == Dekopon::Action::"git.fetch",
    resource == Dekopon::Provider::"git"
) when { context has agent && context.agent == "reviewer" };

// The broker lets an agent use its default login unless a rule forbids it.
@id("app-login")
forbid(
    principal,
    action == Dekopon::Action::"secret.use",
    resource == Dekopon::Secret::"drn:secret:git/app"
) unless {
    principal == Dekopon::Principal::"tester" &&
    context has agent && context.agent == "reviewer" &&
    context.selection == "default" &&
    context.capability == "git.fetch" && context.sink == "httpBasic"
};
