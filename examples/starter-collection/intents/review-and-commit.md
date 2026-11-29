# review-and-commit

Combine the two inputs into one Skill used right before committing:

1. Review the staged change with the three passes of the `review` input,
   without its evaluation files.
2. Once no finding is left, write the commit message as the `commit` input
   describes.

Keep the Skill short: one section per step, no repeated advice.
