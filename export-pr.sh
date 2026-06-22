REPO="PaulJuliusMartinez/jless"
mkdir -p export/prs export/issues

gh pr list -R "$REPO" --state open --json number --jq '.[].number' |
while read -r n; do
  gh pr view -R "$REPO" "$n" --json number,title,body,state,url,author,assignees,labels,createdAt,updatedAt,reviews,commits > "export/prs/pr-${n}.json"
done

gh issue list -R "$REPO" --state open --json number --jq '.[].number' |
while read -r n; do
  gh issue view -R "$REPO" "$n" --json number,title,body,state,url,author,assignees,labels,createdAt,updatedAt,comments > "export/issues/issue-${n}.json"
done
