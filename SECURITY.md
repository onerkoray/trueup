# Security policy

trueup connects to production databases and can write to them, so we treat
these as security issues:

* a plan that writes something other than what `plan show --sql` displays,
* a guard that lets an UPDATE/DELETE affect a row whose old value differs,
* SQL injection through data values or identifiers,
* credentials appearing in reports, plans, logs or error messages.

Please report them privately through GitHub's "Report a vulnerability"
(Security → Advisories) rather than a public issue. You will get an answer
within seven days.
