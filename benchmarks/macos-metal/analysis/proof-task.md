# Addition from the user: prove why, mathematically
Add a section "Proof" to REPORT.md.
1. Define every symbol from the code and columns. Derive an exact identity for the gap g_i between present returns from due time, release lateness and stage times, including the backlog case. Check it on every row and report the largest residual.
2. From it derive Var(g) in terms of the variances, the covariances between stages, and the lag-1 autocovariances. Evaluate each term for F, M and X in each mode. The terms must sum to the measured Var(g); show the residual.
3. Decompose Var(g_M) - Var(g_F) exactly into named terms, with run-level uncertainty. Say which terms carry the difference. Do the same for M - X.
4. Explain mathematically how M can have a lower mean and fewer late frames but a larger gap variance. Treat p99 separately: variance does not determine a quantile.
5. State clearly where the proof stops. The identity proves WHICH terms cause the difference, not the physical cause (clock speed, scheduler, decoder, clip content). For the physical cause, give a model with a falsifiable prediction, test it against the data (or the short permitted experiment), and report the fit and what it fails to explain. If the evidence does not prove a cause, say so.
Include the script that reproduces every number. The final reply may be up to 700 words and should give the key equations in plain text.
