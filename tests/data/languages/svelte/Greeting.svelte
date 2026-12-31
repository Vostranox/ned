<script>
  let guest = "world";
</script>
<!-- Render the greeting twice. -->
{#snippet greeting(name)}
  <p>Hello, {name}!</p>
{/snippet}
{@render greeting(guest)}
{@render greeting("again")}
